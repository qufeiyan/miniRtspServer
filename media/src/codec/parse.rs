use std::io;

use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
};

/// 从 `from` 开始找第一个 start code（`00 00 01` 或 `00 00 00 01`），
/// 返回 (start code 的起始位置, 长度)。
///
/// 只认“完整”的 start code（带边界检查），末尾不完整的前缀（如 `00 00`）
/// 不会被误判，留到下一次 read 追加后再判定。
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i < data.len() {
        if i + 3 <= data.len() && &data[i..i + 3] == b"\x00\x00\x01" {
            return Some((i, 3));
        }
        if i + 4 <= data.len() && &data[i..i + 4] == b"\x00\x00\x00\x01" {
            return Some((i, 4));
        }
        i += 1;
    }
    None
}

/// 在 `data` 里找第一条 NALU 的内容（不含 start code）。
///
/// NALU 结束于下一个 start code；没有下一个时到 `data` 末尾。
pub fn find_nalu(data: &[u8]) -> Option<&[u8]> {
    let (first_pos, first_len) = find_start_code(data, 0)?;
    let nalu_start = first_pos + first_len;
    match find_start_code(data, nalu_start) {
        Some((next_pos, _)) => Some(&data[nalu_start..next_pos]),
        None => Some(&data[nalu_start..]),
    }
}

/// 每次 `read` 的块大小。
///
/// 这只是性能参数（减少系统调用次数），不是 NALU 长度上限——NALU 可以
/// 跨多次 read 在累积缓冲里拼完整，长度只受内存限制。
const READ_CHUNK: usize = 64 * 1024;

/// 在累积缓冲里按 Annex-B start code 切 NALU。
///
/// 裸码流文件（`NaluIterator`）和 PS 解复用（`ps::PsVideoSource`）共用同一
/// 套切分逻辑：调用方只需把 ES 字节 `push` 进来，再不停 `pop` 出完整 NALU。
#[derive(Default)]
pub(crate) struct NaluScanner {
    buf: Vec<u8>,
}

impl NaluScanner {
    pub(crate) fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// 切出一条完整 NALU（有下一个 start code 界定）。无则返回 None。
    ///
    /// 连续的 start code（中间没有 NALU 内容）会被跳过，避免向上层吐出空
    /// NALU 后在 `AuIterator` 里忙循环。
    pub(crate) fn pop(&mut self) -> Option<Vec<u8>> {
        loop {
            let (first_pos, first_len) = find_start_code(&self.buf, 0)?;
            let nalu_start = first_pos + first_len;
            let (next_pos, _) = find_start_code(&self.buf, nalu_start)?;
            let nalu = self.buf[nalu_start..next_pos].to_vec();
            // 丢弃已消费部分（start code + NALU 内容），保留下一个 start code 及其后。
            self.buf.drain(..next_pos);
            if !nalu.is_empty() {
                return Some(nalu);
            }
        }
    }

    /// EOF 时取出缓冲里残留的最后一条 NALU（到缓冲末尾，无下一个 start code），
    /// 并清空缓冲（消费语义）。
    pub(crate) fn pop_tail(&mut self) -> Option<Vec<u8>> {
        let (first_pos, first_len) = find_start_code(&self.buf, 0)?;
        let nalu_start = first_pos + first_len;
        let nalu = self.buf[nalu_start..].to_vec();
        self.buf.clear();
        if nalu.is_empty() {
            None
        } else {
            Some(nalu)
        }
    }

    /// 缓冲里连 start code 都没有时，丢弃“不可能成为 start code 前缀”的
    /// 字节，只保留末尾最多 3 字节，避免无 start code 的病态数据无限累积。
    pub(crate) fn trim_prefix(&mut self) {
        if find_start_code(&self.buf, 0).is_none() && self.buf.len() > 3 {
            let keep = self.buf.len() - 3;
            self.buf.drain(..keep);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.buf.clear();
    }
}

/// 按块流式读取 Annex-B 码流，切成 NALU。
///
/// 文件全程只保留一个读缓冲，不把整段码流读进内存；循环播放时通过
/// `seek(0)` 回到文件头。
pub struct NaluIterator {
    file: File,
    /// 已读入但尚未切出 NALU 的累积字节。
    scanner: NaluScanner,
    /// 每次 `read` 用的临时块。
    read_buf: Vec<u8>,
    infinite: bool,
    /// 自上次回卷以来是否产出过 NALU。用于避免「只有 start code / 没有
    /// start code」的文件在循环模式下无限回卷忙循环。
    emitted_since_rewind: bool,
}

impl NaluIterator {
    pub async fn open(path: &str, infinite: bool) -> io::Result<Self> {
        let file = File::open(path).await?;
        log::debug!("NaluIterator opened {}", path);
        Ok(NaluIterator {
            file,
            scanner: NaluScanner::default(),
            read_buf: vec![0; READ_CHUNK],
            infinite,
            emitted_since_rewind: false,
        })
    }

    /// 读下一条 NALU。EOF 且不循环时返回 `Ok(None)`。
    pub async fn next_nalu(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            if let Some(nalu) = self.scanner.pop() {
                log::debug!("read NALU of length {}", nalu.len());
                self.emitted_since_rewind = true;
                return Ok(Some(nalu));
            }

            self.scanner.trim_prefix();

            let bytes_read = self.file.read(&mut self.read_buf).await?;
            if bytes_read == 0 {
                // EOF：先吐出残留的最后一条 NALU（如有），再处理循环/结束。
                let tail = self.scanner.pop_tail();
                if let Some(nalu) = tail {
                    if self.infinite {
                        self.file.seek(std::io::SeekFrom::Start(0)).await?;
                        self.scanner.clear();
                        self.emitted_since_rewind = false;
                    }
                    return Ok(Some(nalu));
                }

                if self.infinite {
                    // 整轮没有产出任何 NALU（空文件、没有 start code、或只有
                    // 裸 start code）：回卷也没有新内容，直接结束。
                    if !self.emitted_since_rewind {
                        return Ok(None);
                    }
                    self.file.seek(std::io::SeekFrom::Start(0)).await?;
                    self.scanner.clear();
                    self.emitted_since_rewind = false;
                    continue;
                }
                return Ok(None);
            }
            self.scanner.push(&self.read_buf[..bytes_read]);
        }
    }
}

#[derive(Debug, Clone)]
pub enum ParameterSet {
    H264 {
        sps: Vec<u8>,
        pps: Vec<u8>,
    },
    H265 {
        vps: Vec<u8>,
        sps: Vec<u8>,
        pps: Vec<u8>,
    },
    Other,
}

/// 流式扫描码流开头的参数集，判断是 H.264 还是 H.265。
///
/// 只读到参数集凑齐为止，不把文件读进内存；没有参数集时返回 `Other`。
pub async fn parse_parameter_sets(path: &str) -> io::Result<ParameterSet> {
    let mut iter = NaluIterator::open(path, false).await?;

    let mut vps: Vec<u8> = Vec::new();
    let mut sps: Vec<u8> = Vec::new();
    let mut pps: Vec<u8> = Vec::new();
    let mut h264_sps: Vec<u8> = Vec::new();
    let mut h264_pps: Vec<u8> = Vec::new();

    while let Some(nalu) = iter.next_nalu().await? {
        if nalu.is_empty() {
            continue;
        }

        match nalu[0] & 0x1F {
            7 => h264_sps = nalu.clone(),
            8 => h264_pps = nalu.clone(),
            _ => {}
        }
        match (nalu[0] & 0x7E) >> 1 {
            32 => vps = nalu.clone(),
            33 => sps = nalu.clone(),
            34 => pps = nalu.clone(),
            _ => {}
        }

        if !h264_sps.is_empty() && !h264_pps.is_empty() {
            return Ok(ParameterSet::H264 {
                sps: h264_sps,
                pps: h264_pps,
            });
        }
        if !vps.is_empty() && !sps.is_empty() && !pps.is_empty() {
            return Ok(ParameterSet::H265 { vps, sps, pps });
        }
    }

    Ok(ParameterSet::Other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_file(bytes: &[u8]) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("nalu_iter_{}_{}.bin", std::process::id(), n));
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(bytes).unwrap();
        path
    }

    async fn iter(bytes: &[u8], infinite: bool) -> (NaluIterator, PathBuf) {
        let path = temp_file(bytes);
        let iter = NaluIterator::open(path.to_str().unwrap(), infinite)
            .await
            .unwrap();
        (iter, path)
    }

    #[test]
    fn find_nalu_returns_full_tail_without_truncation() {
        // 4 字节起始码 + 5 字节内容，无后续起始码：应返回完整内容，不截断。
        let bytes = [0x00, 0x00, 0x00, 0x01, 0x11, 0x22, 0x33, 0x44, 0x55];
        assert_eq!(find_nalu(&bytes), Some(&bytes[4..9]));
    }

    #[test]
    fn find_nalu_stops_at_next_start_code() {
        let bytes = [
            0x00, 0x00, 0x00, 0x01, 0xAA, 0xBB, // 第一个 NALU
            0x00, 0x00, 0x01, 0xCC, // 第二个（3 字节起始码）
        ];
        assert_eq!(find_nalu(&bytes), Some(&bytes[4..6]));
    }

    #[test]
    fn find_nalu_three_byte_start_code() {
        let bytes = [0x00, 0x00, 0x01, 0x01, 0x02, 0x03];
        assert_eq!(find_nalu(&bytes), Some(&bytes[3..6]));
    }

    #[test]
    fn find_nalu_no_start_code_returns_none() {
        let bytes = [0x01, 0x02, 0x03, 0x04];
        assert_eq!(find_nalu(&bytes), None);
    }

    #[tokio::test]
    async fn nalu_iterator_splits_multiple_nalus() {
        let bytes = [
            0x00, 0x00, 0x00, 0x01, 0x11, 0x22, // NALU1
            0x00, 0x00, 0x01, 0x33, 0x44, // NALU2（3 字节起始码）
            0x00, 0x00, 0x00, 0x01, 0x55, // NALU3
        ];
        let (mut iter, path) = iter(&bytes, false).await;
        assert_eq!(iter.next_nalu().await.unwrap(), Some(vec![0x11, 0x22]));
        assert_eq!(iter.next_nalu().await.unwrap(), Some(vec![0x33, 0x44]));
        assert_eq!(iter.next_nalu().await.unwrap(), Some(vec![0x55]));
        assert_eq!(iter.next_nalu().await.unwrap(), None);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn nalu_iterator_skips_empty_nalus() {
        let bytes = [
            0x00, 0x00, 0x00, 0x01, // 裸 start code
            0x00, 0x00, 0x01, // 紧跟另一个 start code
            0x11, 0x22, // 真正的 NALU
            0x00, 0x00, 0x00, 0x01, 0x33,
        ];
        let (mut iter, path) = iter(&bytes, false).await;
        assert_eq!(iter.next_nalu().await.unwrap(), Some(vec![0x11, 0x22]));
        assert_eq!(iter.next_nalu().await.unwrap(), Some(vec![0x33]));
        assert_eq!(iter.next_nalu().await.unwrap(), None);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn nalu_iterator_handles_nalu_larger_than_read_chunk() {
        // 一条超过 READ_CHUNK 的 NALU，中间不能出现 start code（用 0xAA 填充）。
        let payload = vec![0xAA; READ_CHUNK + 1000];
        let mut bytes = vec![0x00, 0x00, 0x00, 0x01];
        bytes.extend_from_slice(&payload);
        bytes.extend_from_slice(&[0x00, 0x00, 0x01, 0xBB]); // 下一条短 NALU

        let (mut iter, path) = iter(&bytes, false).await;
        assert_eq!(
            iter.next_nalu().await.unwrap().as_deref(),
            Some(payload.as_slice())
        );
        assert_eq!(iter.next_nalu().await.unwrap(), Some(vec![0xBB]));
        assert_eq!(iter.next_nalu().await.unwrap(), None);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn nalu_iterator_loops_when_infinite() {
        let bytes = [
            0x00, 0x00, 0x00, 0x01, 0x11, // NALU1
            0x00, 0x00, 0x01, 0x22, // NALU2
        ];
        let (mut iter, path) = iter(&bytes, true).await;
        assert_eq!(iter.next_nalu().await.unwrap(), Some(vec![0x11]));
        assert_eq!(iter.next_nalu().await.unwrap(), Some(vec![0x22]));
        // 回卷后从头开始
        assert_eq!(iter.next_nalu().await.unwrap(), Some(vec![0x11]));
        assert_eq!(iter.next_nalu().await.unwrap(), Some(vec![0x22]));
        assert_eq!(iter.next_nalu().await.unwrap(), Some(vec![0x11]));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn empty_infinite_stream_ends() {
        let (mut iter, path) = iter(&[], true).await;
        assert_eq!(iter.next_nalu().await.unwrap(), None);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn infinite_stream_without_start_code_ends() {
        // 非 Annex-B 数据：不能无限回卷忙等，应直接结束。
        let (mut iter, path) = iter(&[0x11, 0x22, 0x33], true).await;
        assert_eq!(iter.next_nalu().await.unwrap(), None);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn parse_parameter_sets_finds_h264() {
        let bytes = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x1e, // SPS
            0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80, // PPS
            0x00, 0x00, 0x01, 0x65, 0x88, // IDR
        ];
        let path = temp_file(&bytes);
        match parse_parameter_sets(path.to_str().unwrap()).await.unwrap() {
            ParameterSet::H264 { sps, pps } => {
                assert_eq!(sps[0] & 0x1f, 7);
                assert_eq!(pps[0] & 0x1f, 8);
            }
            _ => panic!("expected H.264 parameter sets"),
        }
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn parse_parameter_sets_finds_h265() {
        let bytes = [
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, // VPS
            0x00, 0x00, 0x00, 0x01, 0x42, 0x01, // SPS
            0x00, 0x00, 0x00, 0x01, 0x44, 0x01, // PPS
            0x00, 0x00, 0x01, 0x26, 0x01, // IDR
        ];
        let path = temp_file(&bytes);
        match parse_parameter_sets(path.to_str().unwrap()).await.unwrap() {
            ParameterSet::H265 { vps, sps, pps } => {
                assert_eq!((vps[0] & 0x7e) >> 1, 32);
                assert_eq!((sps[0] & 0x7e) >> 1, 33);
                assert_eq!((pps[0] & 0x7e) >> 1, 34);
            }
            _ => panic!("expected H.265 parameter sets"),
        }
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn parse_parameter_sets_returns_other_without_params() {
        let bytes = [0x00, 0x00, 0x01, 0x01, 0x02];
        let path = temp_file(&bytes);
        assert!(matches!(
            parse_parameter_sets(path.to_str().unwrap()).await.unwrap(),
            ParameterSet::Other
        ));
        let _ = std::fs::remove_file(&path);
    }
}

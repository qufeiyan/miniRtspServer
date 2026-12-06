use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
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
/// 供 `parse_h264`/`parse_h265` 定位参数集使用。
pub fn find_nalu(data: &[u8]) -> Option<&[u8]> {
    let (first_pos, first_len) = find_start_code(data, 0)?;
    let nalu_start = first_pos + first_len;
    match find_start_code(data, nalu_start) {
        Some((next_pos, _)) => Some(&data[nalu_start..next_pos]),
        None => Some(&data[nalu_start..]),
    }
}

/// Get the index of `needle` in `haystack`.
fn get_index(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let haystack_ptr = haystack.as_ptr();
    let needle_ptr = needle.as_ptr();

    // Safety: The caller must ensure that `needle` is within `haystack`.
    unsafe {
        if needle_ptr >= haystack_ptr && needle_ptr < haystack_ptr.add(haystack.len()) {
            Some(needle_ptr.offset_from(haystack_ptr) as usize)
        } else {
            None
        }
    }
}

/// 每次 `read` 的块大小。
///
/// 这只是性能参数（减少系统调用次数），不再是 NALU 长度上限——NALU 可以
/// 跨多次 read 在累积缓冲里拼完整，长度只受内存限制。
const READ_CHUNK: usize = 64 * 1024;

pub struct NaluIterator {
    file: File,
    /// 已读入但尚未切出 NALU 的累积字节。
    buf: Vec<u8>,
    /// 每次 `read` 用的临时块。
    read_buf: Vec<u8>,
    infinite: bool,
}

impl NaluIterator {
    pub fn new(file: File, infinite: bool) -> Self {
        log::info!("NaluIterator created");
        NaluIterator {
            file,
            buf: Vec::new(),
            read_buf: vec![0; READ_CHUNK],
            infinite,
        }
    }

    /// 从累积缓冲切出一条完整 NALU（有下一个 start code 界定）。无则返回 None。
    fn try_pop_nalu(&mut self) -> Option<Vec<u8>> {
        let (first_pos, first_len) = find_start_code(&self.buf, 0)?;
        let nalu_start = first_pos + first_len;
        let (next_pos, _) = find_start_code(&self.buf, nalu_start)?;
        let nalu = self.buf[nalu_start..next_pos].to_vec();
        // 丢弃已消费部分（start code + NALU 内容），保留下一个 start code 及其后。
        self.buf.drain(..next_pos);
        Some(nalu)
    }

    /// EOF 时取出缓冲里残留的最后一条 NALU（到缓冲末尾，无下一个 start code），
    /// 并清空缓冲（消费语义）。
    fn take_tail_nalu(&mut self) -> Option<Vec<u8>> {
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
}

impl Iterator for NaluIterator {
    type Item = Vec<u8>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(nalu) = self.try_pop_nalu() {
                log::debug!("read NALU of length {}", nalu.len());
                return Some(nalu);
            }

            // 缓冲里连 start code 都没有：丢弃“不可能成为 start code 前缀”的
            // 字节，只保留末尾最多 3 字节，避免无 start code 的病态文件无限累积。
            if find_start_code(&self.buf, 0).is_none() && self.buf.len() > 3 {
                let keep = self.buf.len() - 3;
                self.buf.drain(..keep);
            }

            let bytes_read = self.file.read(&mut self.read_buf).ok()?;
            if bytes_read == 0 {
                // EOF：先吐出残留的最后一条 NALU（如有），再处理循环/结束。
                let tail = self.take_tail_nalu();
                if self.infinite {
                    self.file.seek(SeekFrom::Start(0)).ok()?;
                    self.buf.clear();
                }
                if let Some(nalu) = tail {
                    return Some(nalu);
                }
                if self.infinite {
                    continue;
                }
                return None;
            }
            self.buf.extend_from_slice(&self.read_buf[..bytes_read]);
        }
    }
}

pub enum ParameterSet{
    H264{
        sps: Vec<u8>,
        pps: Vec<u8>,
    },
    H265{
        vps: Vec<u8>,
        sps: Vec<u8>,
        pps: Vec<u8>,
    },
    Other
}

/// `parse_h264`/`parse_h265` 的读缓冲大小。它们只找开头的参数集，一个块足够。
const CHUNK_SIZE: usize = 500 * 1024;

pub fn parse_h264(file: &mut File) -> ParameterSet {
    let mut buffer = vec![0; CHUNK_SIZE];
    let mut sps = vec![];
    let mut pps = vec![];
    let mut is_h264 = false;
    file.seek(SeekFrom::Start(0)).unwrap();
    loop {
        let bytes_read = file.read(&mut buffer).unwrap();
        if bytes_read == 0 {
            break;
        }
        let data = &buffer[..bytes_read];
        match find_nalu(data) {
            Some(nalu) => {
                log::info!("Found NALU of length: {}", nalu.len());
                let nalu_type = nalu[0] & 0x1f;
                if nalu_type == 7 {
                    sps = nalu.to_vec();
                } else if nalu_type == 8 {
                    pps = nalu.to_vec();
                }
                let start_index = get_index(data, nalu).expect("NALU not found in buffer");
                let _ = file.seek(SeekFrom::Current(((nalu.len() + start_index) as i64) - (bytes_read as i64))).unwrap();
            }
            None => {
                log::debug!("No NALU found in this chunk");
            }
        }
        if !sps.is_empty() && !pps.is_empty() {
            is_h264 = true;
            break
        }
    }
    match is_h264 {
        true => ParameterSet::H264{
            sps,
            pps,
        },
        false => ParameterSet::Other,
    }
}

pub fn parse_h265(file: &mut File) -> ParameterSet {
    let mut buffer = vec![0; CHUNK_SIZE];
    let mut vps: Vec<u8> = vec![];
    let mut sps = vec![];
    let mut pps = vec![];
    let mut is_h265 = false;
    file.seek(SeekFrom::Start(0)).unwrap();
    loop {
        let bytes_read = file.read(&mut buffer).unwrap();
        if bytes_read == 0 {
            break;
        }
        let data = &buffer[..bytes_read];
        match find_nalu(data) {
            Some(nalu) => {
                log::info!("Found NALU of length: {}", nalu.len());
                let nalu_type = (nalu[0] & 0x7e) >> 1;
                match nalu_type {
                    32 => vps = nalu.to_vec(),
                    33 => sps = nalu.to_vec(),
                    34 => pps = nalu.to_vec(),
                    _ => (),
                };
                let start_index = get_index(data, nalu).expect("NALU not found in buffer");
                let _ = file.seek(SeekFrom::Current(((nalu.len() + start_index) as i64) - (bytes_read as i64))).unwrap();
            }
            None => {
                log::debug!("No NALU found in this chunk");
            }
        }
        if !vps.is_empty() && !sps.is_empty() && !pps.is_empty() {
            is_h265 = true;
            break
        }
    }
    match is_h265 {
        true => ParameterSet::H265{
            vps,
            sps,
            pps,
        },
        false => ParameterSet::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_file(bytes: &[u8]) -> (File, PathBuf) {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("nalu_iter_{}_{}.bin", std::process::id(), n));
        // File::create 返回只写句柄，写完重新以只读打开给迭代器用。
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(bytes).unwrap();
        }
        let f = File::open(&path).unwrap();
        (f, path)
    }

    #[test]
    fn find_nalu_returns_full_tail_without_truncation() {
        // 4 字节起始码 + 5 字节内容，无后续起始码：应返回完整内容，不截断。
        let data = [0x00, 0x00, 0x00, 0x01, 0x11, 0x22, 0x33, 0x44, 0x55];
        assert_eq!(find_nalu(&data), Some(&data[4..9]));
    }

    #[test]
    fn find_nalu_stops_at_next_start_code() {
        let data = [
            0x00, 0x00, 0x00, 0x01, 0xAA, 0xBB, // 第一个 NALU
            0x00, 0x00, 0x01, 0xCC, // 第二个（3 字节起始码）
        ];
        assert_eq!(find_nalu(&data), Some(&data[4..6]));
    }

    #[test]
    fn find_nalu_three_byte_start_code() {
        let data = [0x00, 0x00, 0x01, 0x01, 0x02, 0x03];
        assert_eq!(find_nalu(&data), Some(&data[3..6]));
    }

    #[test]
    fn find_nalu_no_start_code_returns_none() {
        let data = [0x01, 0x02, 0x03, 0x04];
        assert_eq!(find_nalu(&data), None);
    }

    #[test]
    fn nalu_iterator_splits_multiple_nalus() {
        let bytes = [
            0x00, 0x00, 0x00, 0x01, 0x11, 0x22, // NALU1
            0x00, 0x00, 0x01, 0x33, 0x44, // NALU2（3 字节起始码）
            0x00, 0x00, 0x00, 0x01, 0x55, // NALU3
        ];
        let (file, path) = temp_file(&bytes);
        let mut iter = NaluIterator::new(file, false);
        assert_eq!(iter.next(), Some(vec![0x11, 0x22]));
        assert_eq!(iter.next(), Some(vec![0x33, 0x44]));
        assert_eq!(iter.next(), Some(vec![0x55]));
        assert_eq!(iter.next(), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn nalu_iterator_handles_nalu_larger_than_read_chunk() {
        // 一条超过 READ_CHUNK 的 NALU，中间不能出现 start code（用 0xAA 填充）。
        let payload = vec![0xAA; READ_CHUNK + 1000];
        let mut bytes = vec![0x00, 0x00, 0x00, 0x01];
        bytes.extend_from_slice(&payload);
        bytes.extend_from_slice(&[0x00, 0x00, 0x01, 0xBB]); // 下一条短 NALU

        let (file, path) = temp_file(&bytes);
        let mut iter = NaluIterator::new(file, false);
        assert_eq!(iter.next().as_deref(), Some(payload.as_slice()));
        assert_eq!(iter.next(), Some(vec![0xBB]));
        assert_eq!(iter.next(), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn nalu_iterator_loops_when_infinite() {
        let bytes = [
            0x00, 0x00, 0x00, 0x01, 0x11, // NALU1
            0x00, 0x00, 0x01, 0x22, // NALU2
        ];
        let (file, path) = temp_file(&bytes);
        let mut iter = NaluIterator::new(file, true);
        assert_eq!(iter.next(), Some(vec![0x11]));
        assert_eq!(iter.next(), Some(vec![0x22]));
        // 回卷后从头开始
        assert_eq!(iter.next(), Some(vec![0x11]));
        assert_eq!(iter.next(), Some(vec![0x22]));
        assert_eq!(iter.next(), Some(vec![0x11]));
        let _ = std::fs::remove_file(&path);
    }
}

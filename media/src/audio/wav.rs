//! WAV 流式读取与采样格式转换。
//!
//! 打开时只扫描 RIFF chunk 头，定位 `fmt ` 和 `data`；播放时按块从
//! `data` 读出、解码、下混，不把整个文件放进内存。重采样由
//! [`LinearResampler`] 增量完成，可以跨块保持插值状态。

use std::io::{self, ErrorKind};

use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, BufReader, SeekFrom};

use super::g711::{decode_alaw, decode_ulaw};

/// 每次从 `data` chunk 读取的字节数上限。
const READ_BLOCK: usize = 64 * 1024;

/// `fmt ` chunk 最多读取的字节数，防止异常长度导致大分配。
const FMT_LIMIT: u64 = 64 * 1024;

/// WAV 的采样格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavFormat {
    /// WAV format tag：1=PCM，3=float，6=A-law，7=µ-law。
    pub tag: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub bits: u16,
}

impl WavFormat {
    fn bytes_per_sample(self) -> io::Result<usize> {
        match self.tag {
            1 => match self.bits {
                8 => Ok(1),
                16 => Ok(2),
                24 => Ok(3),
                32 => Ok(4),
                other => Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("unsupported PCM bit depth {other}"),
                )),
            },
            3 => match self.bits {
                32 => Ok(4),
                other => Err(io::Error::new(
                    ErrorKind::InvalidData,
                    format!("unsupported float bit depth {other}"),
                )),
            },
            6 | 7 => Ok(1),
            other => Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("unsupported WAV format {other}"),
            )),
        }
    }

    /// 一帧（所有声道）占用的字节数。
    pub fn frame_bytes(self) -> io::Result<usize> {
        if self.channels == 0 {
            return Err(io::Error::new(ErrorKind::InvalidData, "zero channels"));
        }
        self.bytes_per_sample()?
            .checked_mul(self.channels as usize)
            .filter(|&bytes| bytes > 0)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "invalid frame size"))
    }
}

/// 流式 WAV 读取器：打开时定位 `data`，之后按块读取。
pub struct WavStream {
    reader: BufReader<File>,
    pub format: WavFormat,
    /// `data` payload 的起始偏移。
    data_offset: u64,
    /// `data` 的总长度（已按文件实际大小裁剪）。
    data_len: u64,
    /// 尚未读取的字节数。
    data_remaining: u64,
    frame_bytes: usize,
}

impl WavStream {
    pub async fn open(path: &str) -> io::Result<Self> {
        let file = File::open(path).await?;
        let file_len = file.metadata().await?.len();
        let mut reader = BufReader::new(file);

        let mut head = [0u8; 12];
        if read_up_to(&mut reader, &mut head).await? < head.len() {
            return Err(io::Error::new(ErrorKind::InvalidData, "not a WAV file"));
        }
        if &head[0..4] != b"RIFF" || &head[8..12] != b"WAVE" {
            return Err(io::Error::new(ErrorKind::InvalidData, "not a WAV file"));
        }

        let mut fmt = None;
        let mut data = None;
        let mut pos = 12u64;

        // 允许 `data` 出现在 `fmt ` 之前：先记住位置，找到 `fmt ` 后再定位。
        while fmt.is_none() || data.is_none() {
            if pos.saturating_add(8) > file_len {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    if fmt.is_none() {
                        "missing fmt chunk"
                    } else {
                        "missing data chunk"
                    },
                ));
            }
            reader.seek(SeekFrom::Start(pos)).await?;

            let mut header = [0u8; 8];
            if read_up_to(&mut reader, &mut header).await? < header.len() {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "truncated WAV chunk header",
                ));
            }
            let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as u64;
            let start = pos + 8;

            match &header[0..4] {
                b"fmt " => {
                    let read_len = len.min(FMT_LIMIT) as usize;
                    let mut buf = vec![0u8; read_len];
                    if read_up_to(&mut reader, &mut buf).await? < read_len {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "truncated fmt chunk",
                        ));
                    }
                    fmt = Some(parse_fmt(&buf)?);
                }
                b"data" => {
                    // 部分流式 WAV 会把长度写成 0 或 0xFFFFFFFF，此时以文件尾为准。
                    let available = file_len.saturating_sub(start);
                    let declared = if len == 0 || len > available {
                        available
                    } else {
                        len
                    };
                    data = Some((start, declared));
                }
                _ => {}
            }

            // RIFF chunk 按偶数对齐。
            pos = start.saturating_add(len).saturating_add(len & 1);
        }

        let format =
            fmt.ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing fmt chunk"))?;
        if format.sample_rate == 0 {
            return Err(io::Error::new(ErrorKind::InvalidData, "zero sample rate"));
        }
        let frame_bytes = format.frame_bytes()?;
        let (data_offset, data_len) =
            data.ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing data chunk"))?;

        reader.seek(SeekFrom::Start(data_offset)).await?;
        Ok(Self {
            reader,
            format,
            data_offset,
            data_len,
            data_remaining: data_len,
            frame_bytes,
        })
    }

    /// 读一块并解码、下混成单声道 16-bit 采样；文件尾返回空 `Vec`。
    pub async fn read_mono(&mut self) -> io::Result<Vec<i16>> {
        if self.data_remaining < self.frame_bytes as u64 {
            // 尾部不足一帧的字节直接丢弃，与整文件 `chunks_exact` 的行为一致。
            self.data_remaining = 0;
            return Ok(Vec::new());
        }

        let want = (READ_BLOCK / self.frame_bytes).max(1) * self.frame_bytes;
        let want = want.min(self.data_remaining as usize);
        let mut bytes = vec![0u8; want];
        let read = read_up_to(&mut self.reader, &mut bytes).await?;
        if read < want {
            // 文件被截断：剩余长度不可信，按 EOF 处理。
            self.data_remaining = 0;
        } else {
            self.data_remaining -= read as u64;
        }

        let usable = read / self.frame_bytes * self.frame_bytes;
        bytes.truncate(usable);
        if bytes.is_empty() {
            return Ok(Vec::new());
        }

        let samples = decode_samples(self.format.tag, self.format.bits, &bytes)?;
        Ok(downmix(&samples, self.format.channels))
    }

    /// 回到 `data` 开头，供循环播放使用。
    pub async fn rewind(&mut self) -> io::Result<()> {
        self.reader.seek(SeekFrom::Start(self.data_offset)).await?;
        self.data_remaining = self.data_len;
        Ok(())
    }
}

fn parse_fmt(data: &[u8]) -> io::Result<WavFormat> {
    if data.len() < 16 {
        return Err(io::Error::new(ErrorKind::InvalidData, "short fmt chunk"));
    }
    let mut tag = u16::from_le_bytes([data[0], data[1]]);
    let channels = u16::from_le_bytes([data[2], data[3]]);
    let sample_rate = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let bits = u16::from_le_bytes([data[14], data[15]]);

    // WAVE_FORMAT_EXTENSIBLE: 真正的格式在 SubFormat GUID 的前两字节。
    if tag == 0xFFFE && data.len() >= 26 {
        tag = u16::from_le_bytes([data[24], data[25]]);
    }

    Ok(WavFormat {
        tag,
        channels,
        sample_rate,
        bits,
    })
}

fn decode_samples(format: u16, bits: u16, data: &[u8]) -> io::Result<Vec<i16>> {
    match format {
        1 => decode_pcm(bits, data),
        3 => decode_float(bits, data),
        6 => Ok(data.iter().map(|&b| decode_alaw(b)).collect()),
        7 => Ok(data.iter().map(|&b| decode_ulaw(b)).collect()),
        other => Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("unsupported WAV format {other}"),
        )),
    }
}

fn decode_pcm(bits: u16, data: &[u8]) -> io::Result<Vec<i16>> {
    match bits {
        8 => Ok(data.iter().map(|&b| ((b as i16) - 128) << 8).collect()),
        16 => Ok(data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c))
            .collect()),
        24 => Ok(data
            .as_chunks::<3>()
            .0
            .iter()
            .map(|c| {
                // 24-bit little-endian，取高 16 位。
                i16::from_le_bytes([c[1], c[2]])
            })
            .collect()),
        32 => Ok(data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes([c[2], c[3]]))
            .collect()),
        other => Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("unsupported PCM bit depth {other}"),
        )),
    }
}

fn decode_float(bits: u16, data: &[u8]) -> io::Result<Vec<i16>> {
    if bits != 32 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("unsupported float bit depth {bits}"),
        ));
    }
    Ok(data
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| {
            let f = f32::from_le_bytes(*c);
            (f.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
        })
        .collect())
}

/// 下混到单声道：每个采样点求平均。
pub fn downmix(samples: &[i16], channels: u16) -> Vec<i16> {
    if channels <= 1 {
        return samples.to_vec();
    }
    samples
        .chunks_exact(channels as usize)
        .map(|frame| {
            let sum: i32 = frame.iter().map(|&s| s as i32).sum();
            (sum / channels as i32) as i16
        })
        .collect()
}

/// 增量线性插值重采样器。
///
/// 与“整段 `resample`”保持同样的输出：第 `i` 个输出取源位置
/// `i * source_rate / target_rate`，末样本不足时复制最后一个采样点。
pub struct LinearResampler {
    ratio: f64,
    /// 已推入的源采样总数。
    total_in: u64,
    /// 下一个要输出的序号。
    next_out: u64,
    /// `buf[0]` 对应的源采样绝对下标。
    base: u64,
    buf: Vec<i16>,
    finished: bool,
}

impl LinearResampler {
    pub fn new(source_rate: u32, target_rate: u32) -> Self {
        Self {
            ratio: source_rate as f64 / target_rate as f64,
            total_in: 0,
            next_out: 0,
            base: 0,
            buf: Vec::new(),
            finished: false,
        }
    }

    /// 追加一块源采样。
    pub fn push(&mut self, samples: &[i16]) {
        self.total_in += samples.len() as u64;
        self.buf.extend_from_slice(samples);
    }

    /// 标记源数据结束：最后一个输出可以复制末尾采样点。
    pub fn finish(&mut self) {
        self.finished = true;
    }

    /// 把当前可确定的输出追加到 `out`。
    pub fn produce(&mut self, out: &mut Vec<i16>) {
        loop {
            // 总输出数由源采样总数决定，提前知道部分总数时只会少输出，
            // 后续块到达后自然补齐。
            let limit = (self.total_in as f64 / self.ratio).floor() as u64;
            if self.next_out >= limit {
                break;
            }

            let src = self.next_out as f64 * self.ratio;
            let idx = src.floor() as u64;
            if idx >= self.total_in {
                break;
            }
            let frac = src - idx as f64;

            if idx + 1 >= self.total_in {
                // 需要下一个采样点才能插值；源未结束时等下一块。
                if frac > 0.0 && !self.finished {
                    break;
                }
                out.push(self.buf[(idx - self.base) as usize]);
            } else {
                let a = self.buf[(idx - self.base) as usize] as f64;
                let b = self.buf[(idx + 1 - self.base) as usize] as f64;
                out.push((a + (b - a) * frac) as i16);
            }
            self.next_out += 1;
        }

        self.trim();
    }

    /// 丢弃不会再被引用的前缀，保证缓冲有界。
    fn trim(&mut self) {
        let keep = (self.next_out as f64 * self.ratio).floor() as u64;
        if keep.saturating_sub(self.base) > 4096 {
            let drop = (keep - self.base) as usize;
            self.buf.drain(..drop);
            self.base += drop as u64;
        }
    }

    /// 回到初始状态，配合循环播放。
    pub fn reset(&mut self) {
        self.total_in = 0;
        self.next_out = 0;
        self.base = 0;
        self.buf.clear();
        self.finished = false;
    }
}

/// 尽量填满 `buf`，返回实际读取的字节数；遇到 EOF 提前返回。
pub(crate) async fn read_up_to<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut [u8],
) -> io::Result<usize> {
    let mut read = 0;
    while read < buf.len() {
        match reader.read(&mut buf[read..]).await {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(read)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_path(ext: &str) -> std::path::PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("wav_stream_{}_{}.{ext}", std::process::id(), n))
    }

    fn wav_bytes(
        tag: u16,
        channels: u16,
        sample_rate: u32,
        bits: u16,
        data: &[u8],
        extra: &[(&[u8], &[u8])],
    ) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&0u32.to_le_bytes()); // 先占位，最后回填
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&tag.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&sample_rate.to_le_bytes());
        let block_align = channels as u32 * (bits as u32).div_ceil(8);
        v.extend_from_slice(&(sample_rate * block_align).to_le_bytes());
        v.extend_from_slice(&(block_align as u16).to_le_bytes());
        v.extend_from_slice(&bits.to_le_bytes());

        for (id, payload) in extra {
            v.extend_from_slice(id);
            v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            v.extend_from_slice(payload);
            if payload.len() % 2 == 1 {
                v.push(0);
            }
        }

        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(data);
        if data.len() % 2 == 1 {
            v.push(0);
        }

        let riff_len = (v.len() - 8) as u32;
        v[4..8].copy_from_slice(&riff_len.to_le_bytes());
        v
    }

    fn pcm16_bytes(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    async fn write(bytes: &[u8], ext: &str) -> std::path::PathBuf {
        let path = temp_path(ext);
        tokio::fs::write(&path, bytes).await.unwrap();
        path
    }

    async fn read_all(mut stream: WavStream) -> Vec<i16> {
        let mut out = Vec::new();
        loop {
            let block = stream.read_mono().await.unwrap();
            if block.is_empty() {
                break;
            }
            out.extend(block);
        }
        out
    }

    /// 整段重采样的参考实现（与改造前的 `resample` 一致）。
    fn resample_reference(samples: &[i16], source_rate: u32, target_rate: u32) -> Vec<i16> {
        if samples.is_empty() || source_rate == target_rate {
            return samples.to_vec();
        }
        let ratio = source_rate as f64 / target_rate as f64;
        let out_len = (samples.len() as f64 / ratio).floor() as usize;
        (0..out_len)
            .map(|i| {
                let src = i as f64 * ratio;
                let idx = src.floor() as usize;
                let frac = src - idx as f64;
                let a = samples[idx] as f64;
                let b = samples[(idx + 1).min(samples.len() - 1)] as f64;
                (a + (b - a) * frac) as i16
            })
            .collect()
    }

    #[tokio::test]
    async fn streams_pcm16_stereo_and_resamples() {
        let frames = 2000usize;
        let mut interleaved = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            interleaved.push(i as i16);
            interleaved.push(-(i as i16));
        }
        let path = write(
            &wav_bytes(1, 2, 16000, 16, &pcm16_bytes(&interleaved), &[]),
            "wav",
        )
        .await;

        let stream = WavStream::open(path.to_str().unwrap()).await.unwrap();
        assert_eq!(stream.format.sample_rate, 16000);
        assert_eq!(stream.format.channels, 2);

        let actual = read_all(stream).await;
        let mono: Vec<i16> = interleaved
            .as_chunks::<2>()
            .0
            .iter()
            .map(|f| ((f[0] as i32 + f[1] as i32) / 2) as i16)
            .collect();
        assert_eq!(actual, mono);

        let resampled = resample_reference(&actual, 16000, 8000);
        let expected = resample_reference(&mono, 16000, 8000);
        assert_eq!(resampled, expected);

        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn skips_odd_sized_chunks_and_rewinds() {
        let samples = [1i16, -2, 3, -4, 5, -6, 7, -8];
        let path = write(
            &wav_bytes(
                1,
                1,
                8000,
                16,
                &pcm16_bytes(&samples),
                &[(b"LIST", b"abcde")],
            ),
            "wav",
        )
        .await;

        let mut stream = WavStream::open(path.to_str().unwrap()).await.unwrap();
        let first = stream.read_mono().await.unwrap();
        assert_eq!(first, samples);
        assert!(stream.read_mono().await.unwrap().is_empty());

        stream.rewind().await.unwrap();
        assert_eq!(stream.read_mono().await.unwrap(), samples);

        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn decodes_alaw_wav() {
        let encoded = [0xD5u8, 0xAA, 0x2A, 0x80];
        let path = write(&wav_bytes(6, 1, 8000, 8, &encoded, &[]), "wav").await;

        let stream = WavStream::open(path.to_str().unwrap()).await.unwrap();
        let actual = read_all(stream).await;
        let expected: Vec<i16> = encoded.iter().map(|&b| decode_alaw(b)).collect();
        assert_eq!(actual, expected);

        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn supports_data_before_fmt() {
        // 手工构造 fmt 在 data 之后的文件。
        let pcm = pcm16_bytes(&[10, 20, 30, 40]);
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        v.extend_from_slice(&pcm);
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&8000u32.to_le_bytes());
        v.extend_from_slice(&16000u32.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        let len = (v.len() - 8) as u32;
        v[4..8].copy_from_slice(&len.to_le_bytes());

        let path = write(&v, "wav").await;
        let stream = WavStream::open(path.to_str().unwrap()).await.unwrap();
        assert_eq!(read_all(stream).await, vec![10, 20, 30, 40]);

        let _ = tokio::fs::remove_file(&path).await;
    }

    #[test]
    fn streaming_resampler_matches_whole_file() {
        let samples: Vec<i16> = (0..10_000)
            .map(|i| ((i * 37) % 2001 - 1000) as i16)
            .collect();
        let expected = resample_reference(&samples, 44100, 8000);

        for chunk in [1usize, 7, 160, 1024, 4096] {
            let mut resampler = LinearResampler::new(44100, 8000);
            let mut actual = Vec::new();
            for block in samples.chunks(chunk) {
                resampler.push(block);
                resampler.produce(&mut actual);
            }
            resampler.finish();
            resampler.produce(&mut actual);
            assert_eq!(actual, expected, "chunk size {chunk}");
        }
    }

    #[test]
    fn upsampling_is_supported() {
        let samples = [0i16, 1000, 2000, 3000];
        let expected = resample_reference(&samples, 4000, 8000);

        let mut resampler = LinearResampler::new(4000, 8000);
        let mut actual = Vec::new();
        resampler.push(&samples);
        resampler.produce(&mut actual);
        resampler.finish();
        resampler.produce(&mut actual);
        assert_eq!(actual, expected);
    }

    #[test]
    fn downmix_averages_channels() {
        assert_eq!(downmix(&[100, -100, 200, -200], 2), vec![0, 0]);
        assert_eq!(downmix(&[100, 200], 1), vec![100, 200]);
    }
}

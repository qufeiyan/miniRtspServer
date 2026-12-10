//! ADTS AAC 解析与 AAC-hbr 打包所需的信息。
//!
//! 输入是常见的 `.aac`（ADTS）文件：每帧 7/9 字节头 + raw AAC。
//! RTP 发送时去掉 ADTS 头，按 RFC 3640 AAC-hbr 加上 AU header。

use std::{future::Future, io, io::SeekFrom, pin::Pin};

use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, BufReader},
};

use crate::sdp::{AacFmtp, Fmtp};

use super::source::{AudioCodec, AudioFrame, AudioSource, AudioTrackInfo};

/// ADTS sampling_frequency_index 对应的采样率。
pub const ADTS_SAMPLE_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

const AAC_PAYLOAD_TYPE: u8 = 97;
const AAC_FRAME_SAMPLES: u32 = 1024;
const ADTS_HEADER_LEN: usize = 7;

#[derive(Debug, Clone, Copy)]
pub struct AdtsHeader {
    pub object_type: u8,
    pub sample_rate_index: u8,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_length: usize,
    pub header_len: usize,
    pub samples: u32,
}

pub(crate) fn parse_adts_header(header: &[u8; 7]) -> io::Result<AdtsHeader> {
    if header[0] != 0xFF || (header[1] & 0xF0) != 0xF0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ADTS syncword",
        ));
    }

    let protection_absent = header[1] & 0x01;
    let profile = (header[2] >> 6) & 0x03;
    let sample_rate_index = (header[2] >> 2) & 0x0F;
    let channels = ((header[2] & 0x01) << 2) | ((header[3] >> 6) & 0x03);
    let frame_length = (((header[3] & 0x03) as usize) << 11)
        | ((header[4] as usize) << 3)
        | ((header[5] as usize) >> 5);
    let header_len = if protection_absent == 1 { 7 } else { 9 };
    let blocks = (header[6] & 0x03) as u32;

    if frame_length < header_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ADTS frame shorter than header",
        ));
    }
    if sample_rate_index as usize >= ADTS_SAMPLE_RATES.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "reserved ADTS sample rate index",
        ));
    }
    if channels == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ADTS channel configuration is 0",
        ));
    }

    Ok(AdtsHeader {
        // ADTS profile 0/1/2/3 对应 object type 1/2/3/4。
        object_type: profile + 1,
        sample_rate_index,
        sample_rate: ADTS_SAMPLE_RATES[sample_rate_index as usize],
        channels,
        frame_length,
        header_len,
        samples: AAC_FRAME_SAMPLES * (blocks + 1),
    })
}

fn audio_specific_config(object_type: u8, sample_rate_index: u8, channels: u8) -> [u8; 2] {
    let value = (((object_type as u16) & 0x1F) << 11)
        | (((sample_rate_index as u16) & 0x0F) << 7)
        | (((channels as u16) & 0x0F) << 3);
    value.to_be_bytes()
}

pub(crate) fn au_header(size: usize) -> io::Result<Vec<u8>> {
    if size == 0 || size > 0x1FFF {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("AAC AU size {size} does not fit in 13 bits"),
        ));
    }
    let mut header = Vec::with_capacity(4);
    // AU-headers-length 以 bit 计，单个 AU header 是 16 bit。
    header.extend_from_slice(&16u16.to_be_bytes());
    // AU-size(13) + AU-Index(3)，单 AU 时 index 固定 0。
    header.extend_from_slice(&((size as u16) << 3).to_be_bytes());
    Ok(header)
}

/// 用第一帧 ADTS 头生成 SDP/发送循环所需的音频信息。
pub(crate) fn track_info_from_adts(first: &AdtsHeader) -> AudioTrackInfo {
    let config = audio_specific_config(
        first.object_type,
        first.sample_rate_index,
        first.channels,
    );
    let fmtp = Fmtp::Aac(AacFmtp {
        payload_type: AAC_PAYLOAD_TYPE as u16,
        stream_type: 5,
        profile_level_id: 1,
        mode: "AAC-hbr".to_string(),
        size_length: 13,
        index_length: 3,
        index_delta_length: 3,
        config: config.to_vec(),
    });

    AudioTrackInfo {
        codec: AudioCodec::Aac,
        payload_type: AAC_PAYLOAD_TYPE,
        clock_rate: first.sample_rate,
        channels: first.channels,
        samples_per_frame: first.samples,
        fmtp: Some(fmtp),
    }
}

/// 流式 ADTS 源：只缓冲当前帧，循环播放时 `seek(0)`。
pub struct AacSource {
    reader: BufReader<File>,
    infinite: bool,
    info: AudioTrackInfo,
    /// 已成功读出的帧数，循环日志用。
    frames_read: u64,
}

impl AacSource {
    pub async fn open(path: &str, infinite: bool) -> io::Result<Self> {
        let mut file = File::open(path).await?;
        let mut header = [0u8; ADTS_HEADER_LEN];
        if !read_exact_or_eof(&mut file, &mut header).await? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "AAC file shorter than an ADTS header",
            ));
        }
        let first = parse_adts_header(&header)?;
        file.seek(SeekFrom::Start(0)).await?;

        Ok(Self {
            reader: BufReader::new(file),
            infinite,
            frames_read: 0,
            info: track_info_from_adts(&first),
        })
    }

    async fn read_frame(&mut self) -> io::Result<Option<(Vec<u8>, u32)>> {
        match self.read_one_frame().await {
            Ok(Some(frame)) => Ok(Some(frame)),
            // 干净 EOF：循环时回卷到文件头重读。
            Ok(None) if self.infinite => {
                log::info!(
                    "audio: EOF after {} frames, seek back to start",
                    self.frames_read
                );
                self.reader.seek(SeekFrom::Start(0)).await?;
                self.read_one_frame().await
            }
            Ok(None) => Ok(None),
            // 文件尾有半帧/垃圾字节导致读取或解析失败：回卷后重读一次，
            // 跳过尾部脏数据继续循环；重读仍失败（如空文件）则优雅停止。
            Err(_) if self.infinite => {
                log::warn!(
                    "audio: trailing garbage after {} frames, seek back to start",
                    self.frames_read
                );
                self.reader.seek(SeekFrom::Start(0)).await?;
                match self.read_one_frame().await {
                    Ok(frame) => Ok(frame),
                    Err(_) => {
                        log::error!("audio: re-read after loop failed, stopping stream");
                        Ok(None)
                    }
                }
            }
            Err(error) => Err(error),
        }
    }

    /// 从当前位置读一帧；EOF 返回 `Ok(None)`，半帧/非法头/截断 payload 返回 `Err`。
    async fn read_one_frame(&mut self) -> io::Result<Option<(Vec<u8>, u32)>> {
        let mut header = [0u8; ADTS_HEADER_LEN];
        if !read_exact_or_eof(&mut self.reader, &mut header).await? {
            return Ok(None);
        }

        let parsed = parse_adts_header(&header)?;
        if parsed.header_len == 9 {
            let mut crc = [0u8; 2];
            if !read_exact_or_eof(&mut self.reader, &mut crc).await? {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated ADTS CRC",
                ));
            }
        }

        let payload_len = parsed.frame_length - parsed.header_len;
        let mut data = vec![0u8; payload_len];
        if !read_exact_or_eof(&mut self.reader, &mut data).await? {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ADTS frame",
            ));
        }
        Ok(Some((data, parsed.samples)))
    }
}

impl AudioSource for AacSource {
    fn info(&self) -> &AudioTrackInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Pin<Box<dyn Future<Output = Option<AudioFrame>> + Send + '_>> {
        Box::pin(async move {
            match self.read_frame().await {
                Ok(Some((data, samples))) => {
                    self.frames_read += 1;
                    let header = match au_header(data.len()) {
                        Ok(header) => header,
                        Err(error) => {
                            log::warn!("skip AAC frame: {error}");
                            return None;
                        }
                    };
                    Some(AudioFrame {
                        data,
                        samples,
                        au_header: Some(header),
                    })
                }
                Ok(None) => None,
                Err(error) => {
                    log::warn!("read AAC frame failed: {error}");
                    None
                }
            }
        })
    }
}

/// 读满 `buf`；对端在边界处 EOF 返回 `Ok(false)`，读到一半 EOF 返回 `Err`。
async fn read_exact_or_eof<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut [u8],
) -> io::Result<bool> {
    let mut read = 0;
    while read < buf.len() {
        match reader.read(&mut buf[read..]).await {
            Ok(0) => {
                if read == 0 {
                    return Ok(false);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "partial read",
                ));
            }
            Ok(n) => read += n,
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn adts_header(
        profile: u8,
        sample_rate_index: u8,
        channels: u8,
        frame_length: usize,
    ) -> [u8; 7] {
        let profile = profile & 0x03;
        let channels = channels & 0x07;
        [
            0xFF,
            0xF1, // MPEG-4, layer 0, protection absent
            (profile << 6) | (sample_rate_index << 2) | ((channels >> 2) & 0x01),
            ((channels & 0x03) << 6) | (((frame_length >> 11) & 0x03) as u8),
            ((frame_length >> 3) & 0xFF) as u8,
            (((frame_length & 0x07) << 5) | 0x1F) as u8,
            0xFC, // buffer fullness + 1 raw data block
        ]
    }

    fn temp_file(bytes: &[u8]) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "aac_source_{}_{}.aac",
            std::process::id(),
            n
        ));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    async fn source(bytes: &[u8], infinite: bool) -> (AacSource, PathBuf) {
        let path = temp_file(bytes);
        let src = AacSource::open(path.to_str().unwrap(), infinite)
            .await
            .unwrap();
        (src, path)
    }

    #[test]
    fn parses_adts_header() {
        let header = adts_header(1, 4, 2, 100);
        let parsed = parse_adts_header(&header).unwrap();
        assert_eq!(parsed.object_type, 2); // AAC-LC
        assert_eq!(parsed.sample_rate, 44100);
        assert_eq!(parsed.channels, 2);
        assert_eq!(parsed.frame_length, 100);
        assert_eq!(parsed.header_len, 7);
        assert_eq!(parsed.samples, 1024);
    }

    #[test]
    fn builds_audio_specific_config() {
        let config = audio_specific_config(2, 4, 2);
        assert_eq!(config, [0x12, 0x10]);
    }

    #[test]
    fn builds_au_header() {
        let header = au_header(100).unwrap();
        assert_eq!(header, vec![0x00, 0x10, 0x03, 0x20]);
    }

    #[tokio::test]
    async fn infinite_loop_skips_trailing_garbage() {
        // 两帧 + 5 字节尾部垃圾（半帧），循环读应跳过垃圾、回卷到第一帧。
        let mut bytes = Vec::new();
        let h1 = adts_header(1, 4, 1, 11); // 7 字节头 + 4 字节 payload
        bytes.extend_from_slice(&h1);
        bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let h2 = adts_header(1, 4, 1, 11);
        bytes.extend_from_slice(&h2);
        bytes.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]);
        bytes.extend_from_slice(&[0xFF, 0xF1, 0x50, 0x40, 0x18]); // 尾部垃圾

        let (mut src, path) = source(&bytes, true).await;

        assert_eq!(
            src.next_frame().await.unwrap().data,
            vec![0xDE, 0xAD, 0xBE, 0xEF]
        );
        assert_eq!(
            src.next_frame().await.unwrap().data,
            vec![0x01, 0x02, 0x03, 0x04]
        );
        // 第三帧碰到尾部垃圾，应回卷到第一帧而不是返回 None。
        assert_eq!(
            src.next_frame().await.unwrap().data,
            vec![0xDE, 0xAD, 0xBE, 0xEF]
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn infinite_loop_clean_eof_returns_identical_frames() {
        // 两帧完整 ADTS、无尾部垃圾：干净 EOF 回卷后第一帧应与最初逐字节一致，
        // 证明回卷精确落回帧边界、重读数据无损。
        let mut bytes = Vec::new();
        let h1 = adts_header(1, 4, 1, 11); // 7 头 + 4 payload
        bytes.extend_from_slice(&h1);
        bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let h2 = adts_header(1, 4, 1, 11);
        bytes.extend_from_slice(&h2);
        bytes.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]);

        let (mut src, path) = source(&bytes, true).await;

        let f1 = src.next_frame().await.unwrap().data;
        assert_eq!(f1, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        let f2 = src.next_frame().await.unwrap().data;
        assert_eq!(f2, vec![0x01, 0x02, 0x03, 0x04]);

        // 干净 EOF：回卷后第一帧应与最初逐字节一致。
        let f1_again = src.next_frame().await.unwrap().data;
        assert_eq!(f1_again, f1);
        assert_eq!(f1_again, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        let _ = std::fs::remove_file(&path);
    }
}

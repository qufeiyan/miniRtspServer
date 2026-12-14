//! G.711 A-law / µ-law 编解码与文件源。
//!
//! 输入统一为 16-bit 线性 PCM，输出 8-bit 编码样本。算法与 Sun 的
//! `g711.c` 一致，测试里覆盖了静音和满幅这两个边界值。

use std::{
    future::Future,
    io::{self, SeekFrom},
    pin::Pin,
};

use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, BufReader},
};

use super::source::{AudioCodec, AudioFrame, AudioSource, AudioTrackInfo};
use super::wav;

/// 20ms @ 8kHz。
const SAMPLES_PER_FRAME: usize = 160;

/// A-law 编码。
pub fn encode_alaw(sample: i16) -> u8 {
    let mut pcm = sample >> 3;
    let mask: u8 = if pcm >= 0 {
        0xD5
    } else {
        pcm = -pcm - 1;
        0x55
    };

    let seg = search(pcm, &[0x1F, 0x3F, 0x7F, 0xFF, 0x1FF, 0x3FF, 0x7FF, 0xFFF]);
    if seg >= 8 {
        return 0x7F ^ mask;
    }

    let mut aval = (seg as u8) << 4;
    if seg < 2 {
        aval |= ((pcm >> 1) & 0x0F) as u8;
    } else {
        aval |= ((pcm >> seg) & 0x0F) as u8;
    }
    aval ^ mask
}

/// µ-law 编码。
pub fn encode_ulaw(sample: i16) -> u8 {
    const BIAS: i32 = 0x84;
    const CLIP: i32 = 32635;

    let sign: u8 = if sample < 0 { 0x80 } else { 0x00 };
    let mut magnitude = if sample < 0 {
        -(sample as i32)
    } else {
        sample as i32
    };
    if magnitude > CLIP {
        magnitude = CLIP;
    }
    magnitude += BIAS;

    // exponent = floor(log2(magnitude)) - 7，限制在 0..=7。
    let exponent = if magnitude < 256 {
        0
    } else {
        (31 - (magnitude >> 7).leading_zeros()) as u8
    };
    let mantissa = ((magnitude >> (exponent + 3)) & 0x0F) as u8;
    !(sign | (exponent << 4) | mantissa)
}

/// A-law 解码，主要用于解析 A-law WAV。
pub fn decode_alaw(value: u8) -> i16 {
    let value = value ^ 0x55;
    let mut sample = ((value & 0x0F) as i16) << 4;
    let seg = ((value & 0x70) >> 4) as i16;
    if seg == 0 {
        sample += 8;
    } else {
        sample = (sample + 0x108) << (seg - 1);
    }
    if value & 0x80 != 0 {
        sample
    } else {
        -sample
    }
}

/// µ-law 解码，主要用于解析 µ-law WAV。
pub fn decode_ulaw(value: u8) -> i16 {
    let value = !value;
    let sign = value & 0x80;
    let exponent = ((value >> 4) & 0x07) as i16;
    let mantissa = (value & 0x0F) as i16;
    let mut sample = ((mantissa << 3) + 0x84) << exponent;
    sample -= 0x84;
    if sign != 0 {
        -sample
    } else {
        sample
    }
}

fn search(value: i16, table: &[i16]) -> usize {
    for (i, &limit) in table.iter().enumerate() {
        if value <= limit {
            return i;
        }
    }
    table.len()
}

/// G.711 数据来源。
enum Backend {
    /// 已编码的 G.711 文件：按字节流读取。
    Encoded(File),
    /// WAV：按块解码、下混，必要时增量重采样。
    Wav {
        stream: wav::WavStream,
        resampler: Option<wav::LinearResampler>,
    },
    /// 裸 PCM：约定 8kHz、单声道、16-bit little-endian。
    Pcm(BufReader<File>),
}

/// 从 WAV / 裸 PCM / 已编码 G.711 文件读取音频，按 20ms 一帧输出。
pub struct G711Source {
    info: AudioTrackInfo,
    backend: Backend,
    infinite: bool,
    /// 已编码、尚未切帧的字节。
    pending: Vec<u8>,
    /// `pending` 中已消费到的位置。
    pending_pos: usize,
    /// 本轮播放是否读到过数据，避免空文件在循环模式下空转。
    produced: bool,
}

impl G711Source {
    /// 打开已编码的 G.711 文件（`.alaw`/`.ulaw`/`.pcma`/`.pcmu`）。
    pub async fn open_encoded(path: &str, infinite: bool, codec: AudioCodec) -> io::Result<Self> {
        Ok(Self::new(
            track_info(codec),
            Backend::Encoded(File::open(path).await?),
            infinite,
        ))
    }

    /// 打开 WAV 文件：`fmt ` 决定输出编码，采样率不是 8kHz 时增量重采样。
    pub async fn open_wav(path: &str, infinite: bool) -> io::Result<Self> {
        let stream = wav::WavStream::open(path).await?;
        let codec = match stream.format.tag {
            7 => AudioCodec::Pcmu,
            // PCM/float/A-law WAV 默认按 A-law 发送。
            _ => AudioCodec::Pcma,
        };
        let resampler = (stream.format.sample_rate != 8000)
            .then(|| wav::LinearResampler::new(stream.format.sample_rate, 8000));
        Ok(Self::new(
            track_info(codec),
            Backend::Wav { stream, resampler },
            infinite,
        ))
    }

    /// 打开裸 PCM 文件（8kHz、单声道、16-bit little-endian）。
    pub async fn open_pcm(path: &str, infinite: bool, codec: AudioCodec) -> io::Result<Self> {
        let file = File::open(path).await?;
        Ok(Self::new(
            track_info(codec),
            Backend::Pcm(BufReader::new(file)),
            infinite,
        ))
    }

    fn new(info: AudioTrackInfo, backend: Backend, infinite: bool) -> Self {
        Self {
            info,
            backend,
            infinite,
            pending: Vec::new(),
            pending_pos: 0,
            produced: false,
        }
    }

    fn silence(&self) -> u8 {
        match self.info.codec {
            AudioCodec::Pcmu => encode_ulaw(0),
            _ => encode_alaw(0),
        }
    }

    /// 读一块源数据并编码追加到 `pending`；返回是否可能还有后续数据。
    async fn fill(&mut self) -> io::Result<bool> {
        let codec = self.info.codec;
        match &mut self.backend {
            Backend::Encoded(file) => {
                let mut buf = [0u8; 8192];
                let n = file.read(&mut buf).await?;
                self.pending.extend_from_slice(&buf[..n]);
                Ok(n > 0)
            }
            Backend::Wav { stream, resampler } => {
                let block = stream.read_mono().await?;
                let eof = block.is_empty();
                let mut samples = Vec::new();
                match resampler {
                    Some(resampler) => {
                        resampler.push(&block);
                        if eof {
                            resampler.finish();
                        }
                        resampler.produce(&mut samples);
                    }
                    None => samples = block,
                }
                self.pending.extend(
                    samples
                        .into_iter()
                        .map(|sample| encode_sample(codec, sample)),
                );
                Ok(!eof)
            }
            Backend::Pcm(reader) => {
                let mut bytes = [0u8; 8192];
                let n = wav::read_up_to(reader, &mut bytes).await?;
                let usable = n / 2 * 2;
                self.pending.extend(
                    bytes[..usable]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| encode_sample(codec, i16::from_le_bytes(*c))),
                );
                Ok(n > 0)
            }
        }
    }

    /// 取出一整帧；不足一帧返回 `None`。
    fn take_frame(&mut self) -> Option<Vec<u8>> {
        if self.pending.len() - self.pending_pos < SAMPLES_PER_FRAME {
            return None;
        }
        let start = self.pending_pos;
        let data = self.pending[start..start + SAMPLES_PER_FRAME].to_vec();
        self.pending_pos += SAMPLES_PER_FRAME;
        // 避免长期持有已经消费的前缀。
        if self.pending_pos >= 4096 {
            self.pending.drain(..self.pending_pos);
            self.pending_pos = 0;
        }
        Some(data)
    }

    /// 文件尾：把剩余字节用静音补齐成一帧。
    fn take_final_frame(&mut self, silence: u8) -> Option<Vec<u8>> {
        let remaining = self.pending.len() - self.pending_pos;
        if remaining == 0 {
            return None;
        }
        let mut data = self.pending[self.pending_pos..].to_vec();
        data.resize(SAMPLES_PER_FRAME, silence);
        self.pending.clear();
        self.pending_pos = 0;
        Some(data)
    }

    /// 回到文件开头，供循环播放使用。
    async fn rewind(&mut self) -> io::Result<()> {
        match &mut self.backend {
            Backend::Encoded(file) => {
                file.seek(SeekFrom::Start(0)).await?;
            }
            Backend::Wav { stream, resampler } => {
                stream.rewind().await?;
                if let Some(resampler) = resampler {
                    resampler.reset();
                }
            }
            Backend::Pcm(reader) => {
                reader.seek(SeekFrom::Start(0)).await?;
            }
        }
        self.pending.clear();
        self.pending_pos = 0;
        self.produced = false;
        Ok(())
    }
}

fn encode_sample(codec: AudioCodec, sample: i16) -> u8 {
    match codec {
        AudioCodec::Pcmu => encode_ulaw(sample),
        // 这个源只用于 G.711；AAC 分支不会走到。
        _ => encode_alaw(sample),
    }
}

fn track_info(codec: AudioCodec) -> AudioTrackInfo {
    AudioTrackInfo {
        codec,
        payload_type: codec.payload_type(),
        clock_rate: 8000,
        channels: 1,
        samples_per_frame: SAMPLES_PER_FRAME as u32,
        fmtp: None,
    }
}

impl AudioSource for G711Source {
    fn info(&self) -> &AudioTrackInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Pin<Box<dyn Future<Output = Option<AudioFrame>> + Send + '_>> {
        Box::pin(async move {
            let silence = self.silence();
            loop {
                if let Some(data) = self.take_frame() {
                    return Some(AudioFrame {
                        data,
                        samples: SAMPLES_PER_FRAME as u32,
                        au_header: None,
                    });
                }

                match self.fill().await {
                    Ok(true) => self.produced = true,
                    Ok(false) => {
                        // 文件尾：先输出补静音的最后一帧，再决定回卷还是结束。
                        if let Some(data) = self.take_final_frame(silence) {
                            return Some(AudioFrame {
                                data,
                                samples: SAMPLES_PER_FRAME as u32,
                                au_header: None,
                            });
                        }
                        if self.infinite && self.produced {
                            if let Err(error) = self.rewind().await {
                                log::debug!("audio rewind failed: {error}");
                                return None;
                            }
                            continue;
                        }
                        return None;
                    }
                    Err(error) => {
                        log::debug!("read audio frame failed: {error}");
                        return None;
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_encodes_to_standard_values() {
        assert_eq!(encode_alaw(0), 0xD5);
        assert_eq!(encode_ulaw(0), 0xFF);
    }

    #[test]
    fn full_scale_values() {
        assert_eq!(encode_alaw(i16::MAX), 0xAA);
        assert_eq!(encode_alaw(i16::MIN), 0x2A);
        assert_eq!(encode_ulaw(i16::MAX), 0x80);
        assert_eq!(encode_ulaw(i16::MIN), 0x00);
    }

    #[tokio::test]
    async fn encoded_file_streams_pads_and_loops() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);

        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("g711_stream_{}_{}.alaw", std::process::id(), n));
        let bytes: Vec<u8> = (0..200).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();

        // A-law 与 µ-law 走同一套流式读取逻辑，只是补齐静音字节不同。
        for (codec, silence) in [
            (AudioCodec::Pcma, encode_alaw(0)),
            (AudioCodec::Pcmu, encode_ulaw(0)),
        ] {
            let mut source = G711Source::open_encoded(path.to_str().unwrap(), true, codec)
                .await
                .unwrap();

            assert_eq!(source.next_frame().await.unwrap().data, &bytes[..160]);
            let last = source.next_frame().await.unwrap();
            assert_eq!(&last.data[..40], &bytes[160..]);
            assert!(last.data[40..].iter().all(|&byte| byte == silence));
            // 已到 EOF，循环模式应回到文件开头重新读第一帧。
            assert_eq!(source.next_frame().await.unwrap().data, &bytes[..160]);
        }

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn wav_source_streams_resamples_pads_and_loops() {
        let samples: Vec<i16> = (0..200).map(|i| (i * 100) as i16).collect();
        let bytes = wav_pcm16(&samples, 16000, 1);
        let path = temp_path("wav");
        std::fs::write(&path, &bytes).unwrap();

        let mut source = G711Source::open_wav(path.to_str().unwrap(), true)
            .await
            .unwrap();
        let silence = encode_alaw(0);

        // 16k → 8k：线性插值取偶数下标，共 100 个样本。
        let expected: Vec<u8> = samples
            .iter()
            .step_by(2)
            .map(|&sample| encode_alaw(sample))
            .collect();
        assert_eq!(expected.len(), 100);

        let first = source.next_frame().await.unwrap();
        assert_eq!(first.samples, 160);
        assert_eq!(&first.data[..100], &expected[..]);
        assert!(first.data[100..].iter().all(|&byte| byte == silence));

        // 循环模式回到开头，内容与第一帧一致。
        let second = source.next_frame().await.unwrap();
        assert_eq!(second.data, first.data);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn pcm_source_streams_odd_tail_and_loops() {
        let samples: Vec<i16> = (0..200).map(|i| (i * 37) as i16).collect();
        let mut bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        // 尾部多一个字节，应当被丢弃而不是破坏后续对齐。
        bytes.push(0x7F);

        let path = temp_path("pcm");
        std::fs::write(&path, &bytes).unwrap();

        let mut source = G711Source::open_pcm(path.to_str().unwrap(), true, AudioCodec::Pcma)
            .await
            .unwrap();
        let silence = encode_alaw(0);

        let first = source.next_frame().await.unwrap();
        let expected: Vec<u8> = samples[..160]
            .iter()
            .map(|&sample| encode_alaw(sample))
            .collect();
        assert_eq!(first.data, expected);

        let last = source.next_frame().await.unwrap();
        let tail: Vec<u8> = samples[160..]
            .iter()
            .map(|&sample| encode_alaw(sample))
            .collect();
        assert_eq!(&last.data[..40], &tail[..]);
        assert!(last.data[40..].iter().all(|&byte| byte == silence));

        // 循环后重新读到第一帧。
        assert_eq!(source.next_frame().await.unwrap().data, first.data);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn finite_pcm_stops_after_padding() {
        let samples = [1000i16, -1000, 2000];
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let path = temp_path("pcm");
        std::fs::write(&path, &bytes).unwrap();

        let mut source = G711Source::open_pcm(path.to_str().unwrap(), false, AudioCodec::Pcma)
            .await
            .unwrap();
        let frame = source.next_frame().await.unwrap();
        assert_eq!(
            &frame.data[..3],
            &samples.map(encode_alaw)[..],
            "短文件应补静音后输出一帧"
        );
        assert!(source.next_frame().await.is_none());

        let _ = std::fs::remove_file(&path);
    }

    fn temp_path(ext: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);

        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("g711_stream_{}_{}.{ext}", std::process::id(), n))
    }

    fn wav_pcm16(samples: &[i16], sample_rate: u32, channels: u16) -> Vec<u8> {
        let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let block_align = channels as u32 * 2;
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&((36 + data.len()) as u32).to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&sample_rate.to_le_bytes());
        v.extend_from_slice(&(sample_rate * block_align).to_le_bytes());
        v.extend_from_slice(&(block_align as u16).to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(&data);
        v
    }

    #[test]
    fn roundtrip_is_close_for_typical_speech_levels() {
        for sample in [
            -30000i16, -20000, -10000, -1000, 0, 1000, 10000, 20000, 30000,
        ] {
            let a = decode_alaw(encode_alaw(sample));
            let u = decode_ulaw(encode_ulaw(sample));
            assert!(
                (a as i32 - sample as i32).abs() < 1500,
                "alaw {sample} -> {a}"
            );
            assert!(
                (u as i32 - sample as i32).abs() < 1500,
                "ulaw {sample} -> {u}"
            );
        }
    }
}

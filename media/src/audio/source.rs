//! 音频源抽象。
//!
//! `AudioSource` 只负责按帧产生编码后的 payload，RTP 打包由
//! `rtp::rtp_audio` 负责。这样 G.711 和 AAC 可以共用同一个发送循环。

use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

use tokio::io::AsyncReadExt;

use crate::sdp::Fmtp;

use super::aac::AacSource;
use super::g711::G711Source;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    Pcma,
    Pcmu,
    Aac,
}

impl AudioCodec {
    pub fn payload_type(self) -> u8 {
        match self {
            AudioCodec::Pcma => 8,
            AudioCodec::Pcmu => 0,
            AudioCodec::Aac => 97,
        }
    }

    pub fn encoding_name(self) -> &'static str {
        match self {
            AudioCodec::Pcma => "PCMA",
            AudioCodec::Pcmu => "PCMU",
            AudioCodec::Aac => "MPEG4-GENERIC",
        }
    }

    pub fn clock_rate(self) -> u32 {
        match self {
            AudioCodec::Pcma | AudioCodec::Pcmu => 8000,
            // AAC 的真实采样率在 ADTS 头里，这里只是兜底值。
            AudioCodec::Aac => 44100,
        }
    }

}

#[derive(Debug, Clone)]
pub struct AudioTrackInfo {
    pub codec: AudioCodec,
    pub payload_type: u8,
    pub clock_rate: u32,
    pub channels: u8,
    /// 一帧对应的 RTP 时间戳增量。
    pub samples_per_frame: u32,
    pub fmtp: Option<Fmtp>,
}

impl AudioTrackInfo {
    /// 一帧的播放时长，用于发送节流。
    pub fn frame_duration(&self) -> Duration {
        // 用纳秒精度，避免微秒截断让发送节流偏快。例如 AAC 的
        // 1024/44100 = 23219.95us，用微秒会被截成 23219us，音频时钟
        // 长期快约 0.004%，与视频时间戳一起累积成音视频漂移。
        let nanos =
            (self.samples_per_frame as u64 * 1_000_000_000) / self.clock_rate.max(1) as u64;
        Duration::from_nanos(nanos.max(1))
    }
}

#[derive(Debug)]
pub struct AudioFrame {
    /// 编码后的原始 payload。AAC 是去掉 ADTS 头后的 raw frame；G.711 是编码字节。
    pub data: Vec<u8>,
    /// 该帧对应的 RTP 时间戳增量。
    pub samples: u32,
    /// AAC-hbr 的 AU header（AU-headers-length + AU-size/index）。
    /// G.711 为 None。
    pub au_header: Option<Vec<u8>>,
}

pub trait AudioSource: Send {
    fn info(&self) -> &AudioTrackInfo;
    /// 读下一帧。所有格式都按块从文件读取，所以返回 boxed future。
    fn next_frame(&mut self) -> Pin<Box<dyn Future<Output = Option<AudioFrame>> + Send + '_>>;
}

pub async fn open_audio_source(path: &str, infinite: bool) -> io::Result<Box<dyn AudioSource>> {
    // PS 容器里音频和视频复用同一个文件，先按文件头识别，避免依赖扩展名。
    if crate::ps::is_ps_file(path).await? {
        return Ok(Box::new(crate::ps::PsAudioSource::open(path, infinite).await?));
    }

    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    // 显式标注 trait object，避免 rust-analyzer 把第一个分支的
    // Box<AacSource> 当成整个 match 的类型（rustc 能自动强制转换，RA 不行）。
    let source: Box<dyn AudioSource> = match ext.as_str() {
        "aac" | "adts" => Box::new(AacSource::open(path, infinite).await?),
        // WAV/裸 PCM 同样按块读取，边解码边转换成 G.711 帧。
        "wav" => Box::new(G711Source::open_wav(path, infinite).await?),
        "pcm" | "raw" => Box::new(
            G711Source::open_pcm(path, infinite, AudioCodec::Pcma).await?,
        ),
        // 已编码的 G.711 直接流式读取，不占整文件内存。
        "alaw" | "g711a" | "pcma" => Box::new(
            G711Source::open_encoded(path, infinite, AudioCodec::Pcma).await?,
        ),
        "ulaw" | "g711u" | "pcmu" => Box::new(
            G711Source::open_encoded(path, infinite, AudioCodec::Pcmu).await?,
        ),
        _ => {
            // 没有扩展名时按文件头猜：RIFF 开头当 WAV，否则按 16-bit PCM。
            let mut head = [0u8; 12];
            let mut file = tokio::fs::File::open(path).await?;
            let read = file.read(&mut head).await?;
            if read >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE" {
                Box::new(G711Source::open_wav(path, infinite).await?)
            } else {
                Box::new(
                    G711Source::open_pcm(path, infinite, AudioCodec::Pcma).await?,
                )
            }
        }
    };

    Ok(source)
}

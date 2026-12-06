//! G.711 A-law / µ-law 编解码与文件源。
//!
//! 输入统一为 16-bit 线性 PCM，输出 8-bit 编码样本。算法与 Sun 的
//! `g711.c` 一致，测试里覆盖了静音和满幅这两个边界值。

use std::fs;
use std::io;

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

    let seg = search(
        pcm,
        &[0x1F, 0x3F, 0x7F, 0xFF, 0x1FF, 0x3FF, 0x7FF, 0xFFF],
    );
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

/// 从 WAV / 裸 PCM / 已编码 G.711 文件读取音频，按 20ms 一帧输出。
pub struct G711Source {
    info: AudioTrackInfo,
    encoded: Vec<u8>,
    pos: usize,
    infinite: bool,
}

impl G711Source {
    pub fn open_wav(path: &str, infinite: bool) -> io::Result<Self> {
        let bytes = fs::read(path)?;
        Self::from_wav_bytes(&bytes, infinite)
    }

    pub(crate) fn from_wav_bytes(bytes: &[u8], infinite: bool) -> io::Result<Self> {
        let wav = wav::parse_wav(bytes)?;
        let codec = match wav.format {
            7 => AudioCodec::Pcmu,
            6 => AudioCodec::Pcma,
            // PCM/float 输入默认按 A-law 发送。
            _ => AudioCodec::Pcma,
        };
        let mono = wav::downmix(&wav.samples, wav.channels);
        let samples = wav::resample(&mono, wav.sample_rate, 8000);
        Ok(Self::from_samples(samples, codec, infinite))
    }

    pub fn open_pcm(path: &str, infinite: bool, codec: AudioCodec) -> io::Result<Self> {
        let bytes = fs::read(path)?;
        Ok(Self::from_pcm_bytes(&bytes, infinite, codec))
    }

    pub(crate) fn from_pcm_bytes(
        bytes: &[u8],
        infinite: bool,
        codec: AudioCodec,
    ) -> Self {
        // 裸 PCM 约定为 8kHz、单声道、16-bit little-endian。
        let samples = bytes
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        Self::from_samples(samples, codec, infinite)
    }

    pub fn open_encoded(path: &str, infinite: bool, codec: AudioCodec) -> io::Result<Self> {
        let encoded = fs::read(path)?;
        Ok(Self {
            info: track_info(codec),
            encoded,
            pos: 0,
            infinite,
        })
    }

    fn from_samples(samples: Vec<i16>, codec: AudioCodec, infinite: bool) -> Self {
        let encoded = samples
            .into_iter()
            .map(|sample| match codec {
                AudioCodec::Pcma => encode_alaw(sample),
                AudioCodec::Pcmu => encode_ulaw(sample),
                // 这个构造函数只用于 G.711。
                AudioCodec::Aac => encode_alaw(sample),
            })
            .collect();
        Self {
            info: track_info(codec),
            encoded,
            pos: 0,
            infinite,
        }
    }

    fn silence(&self) -> u8 {
        match self.info.codec {
            AudioCodec::Pcmu => encode_ulaw(0),
            _ => encode_alaw(0),
        }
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

    fn next_frame(&mut self) -> Option<AudioFrame> {
        if self.encoded.is_empty() {
            return None;
        }
        if self.pos >= self.encoded.len() {
            if self.infinite {
                self.pos = 0;
            } else {
                return None;
            }
        }

        let end = (self.pos + SAMPLES_PER_FRAME).min(self.encoded.len());
        let mut data = self.encoded[self.pos..end].to_vec();
        if data.len() < SAMPLES_PER_FRAME {
            data.extend(std::iter::repeat_n(self.silence(), SAMPLES_PER_FRAME - data.len()));
        }
        self.pos = end;

        Some(AudioFrame {
            data,
            samples: SAMPLES_PER_FRAME as u32,
            au_header: None,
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

    #[test]
    fn roundtrip_is_close_for_typical_speech_levels() {
        for sample in [-30000i16, -20000, -10000, -1000, 0, 1000, 10000, 20000, 30000] {
            let a = decode_alaw(encode_alaw(sample));
            let u = decode_ulaw(encode_ulaw(sample));
            assert!((a as i32 - sample as i32).abs() < 1500, "alaw {sample} -> {a}");
            assert!((u as i32 - sample as i32).abs() < 1500, "ulaw {sample} -> {u}");
        }
    }
}

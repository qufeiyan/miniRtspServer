//! 最小 WAV 读取器。
//!
//! 只做服务器需要的事情：把 RIFF/WAVE 里的 samples 取出来，支持
//! PCM 8/16/24/32-bit、float32、A-law、µ-law。采样率转换和声道
//! 下混由调用方按需处理。

use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

use super::g711::{decode_alaw, decode_ulaw};

#[derive(Debug, Clone)]
pub struct WavData {
    pub samples: Vec<i16>,
    pub sample_rate: u32,
    pub channels: u16,
    /// WAV format tag: 1=PCM, 3=float, 6=A-law, 7=µ-law.
    pub format: u16,
}

pub fn read_wav(path: impl AsRef<Path>) -> io::Result<WavData> {
    let bytes = fs::read(path)?;
    parse_wav(&bytes)
}

pub(crate) fn parse_wav(bytes: &[u8]) -> io::Result<WavData> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(io::Error::new(ErrorKind::InvalidData, "not a WAV file"));
    }

    let mut fmt = None;
    let mut data = None;
    let mut pos = 12usize;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let start = pos + 8;
        let end = start.saturating_add(len).min(bytes.len());

        match id {
            b"fmt " => fmt = Some(parse_fmt(&bytes[start..end])?),
            b"data" => data = Some(&bytes[start..end]),
            _ => {}
        }

        // RIFF chunk 按偶数对齐。
        pos = start.saturating_add(len).saturating_add(len & 1);
    }

    let (format, channels, sample_rate, bits) =
        fmt.ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing fmt chunk"))?;
    let data = data.ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "missing data chunk"))?;

    if channels == 0 {
        return Err(io::Error::new(ErrorKind::InvalidData, "zero channels"));
    }

    let samples = decode_samples(format, bits, data)?;
    Ok(WavData {
        samples,
        sample_rate,
        channels,
        format,
    })
}

fn parse_fmt(data: &[u8]) -> io::Result<(u16, u16, u32, u16)> {
    if data.len() < 16 {
        return Err(io::Error::new(ErrorKind::InvalidData, "short fmt chunk"));
    }
    let mut format = u16::from_le_bytes([data[0], data[1]]);
    let channels = u16::from_le_bytes([data[2], data[3]]);
    let sample_rate = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let bits = u16::from_le_bytes([data[14], data[15]]);

    // WAVE_FORMAT_EXTENSIBLE: 真正的格式在 SubFormat GUID 的前两字节。
    if format == 0xFFFE && data.len() >= 26 {
        format = u16::from_le_bytes([data[24], data[25]]);
    }

    Ok((format, channels, sample_rate, bits))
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
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect()),
        24 => Ok(data
            .chunks_exact(3)
            .map(|c| {
                // 24-bit little-endian，取高 16 位。
                i16::from_le_bytes([c[1], c[2]])
            })
            .collect()),
        32 => Ok(data
            .chunks_exact(4)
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
        .chunks_exact(4)
        .map(|c| {
            let f = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            (f.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
        })
        .collect())
}

/// 下混到单声道。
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

/// 线性插值重采样到 `target_rate`。
pub fn resample(samples: &[i16], source_rate: u32, target_rate: u32) -> Vec<i16> {
    if samples.is_empty() || source_rate == 0 || source_rate == target_rate {
        return samples.to_vec();
    }

    let ratio = source_rate as f64 / target_rate as f64;
    let out_len = (samples.len() as f64 / ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_len);

    for i in 0..out_len {
        let src = i as f64 * ratio;
        let idx = src.floor() as usize;
        let frac = src - idx as f64;
        let a = samples[idx] as f64;
        let b = samples[(idx + 1).min(samples.len() - 1)] as f64;
        out.push((a + (b - a) * frac) as i16);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm16_wav(samples: &[i16], sample_rate: u32, channels: u16) -> Vec<u8> {
        let data_len = samples.len() * 2;
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&sample_rate.to_le_bytes());
        v.extend_from_slice(&(sample_rate * channels as u32 * 2).to_le_bytes());
        v.extend_from_slice(&(channels * 2).to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(data_len as u32).to_le_bytes());
        for s in samples {
            v.extend_from_slice(&s.to_le_bytes());
        }
        v
    }

    #[test]
    fn parses_pcm16_mono() {
        let bytes = pcm16_wav(&[0, 1000, -1000, 32767], 8000, 1);
        let wav = parse_wav(&bytes).unwrap();
        assert_eq!(wav.sample_rate, 8000);
        assert_eq!(wav.channels, 1);
        assert_eq!(wav.samples, vec![0, 1000, -1000, 32767]);
    }

    #[test]
    fn downsamples_and_downmixes() {
        let bytes = pcm16_wav(&[100, -100, 200, -200, 300, -300, 400, -400], 16000, 2);
        let wav = parse_wav(&bytes).unwrap();
        let mono = downmix(&wav.samples, wav.channels);
        assert_eq!(mono, vec![0, 0, 0, 0]);
        let resampled = resample(&mono, wav.sample_rate, 8000);
        assert_eq!(resampled.len(), 2);
    }
}

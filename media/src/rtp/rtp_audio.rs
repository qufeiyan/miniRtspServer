//! 音频 RTP 打包。
//!
//! G.711 一帧 160 样本 = 一个 RTP 包；AAC 一个 ADTS frame 是一个 AU，
//! 超过 MTU 时按 RFC 3640 拆成多个 RTP 包，时间戳不变，marker 打在
//! 最后一个分片。

use crate::audio::AudioSource;
use crate::rtp::rtp_packet::{RtpOutput, RtpPacket, RtpSink, RtpStats, RTP_MAX_PAYLOAD_SIZE};
use std::{
    future::Future,
    pin::Pin,
    time::{Duration, Instant},
};

pub struct RtpSinkAudio {
    source: Box<dyn AudioSource>,
    packet: RtpPacket,
    first_packet: bool,
    packets: u32,
    octets: u32,
    last_rtp: u32,
    last_sent: Option<Instant>,
}

impl RtpSinkAudio {
    pub fn new(source: Box<dyn AudioSource>, ssrc: u32) -> Self {
        let payload_type = source.info().payload_type;
        Self {
            source,
            packet: RtpPacket::new(payload_type, 0, 0, ssrc, false),
            first_packet: true,
            packets: 0,
            octets: 0,
            last_rtp: 0,
            last_sent: None,
        }
    }
}

impl RtpSink for RtpSinkAudio {
    fn handle_next<'a>(
        &'a mut self,
        out: &'a mut dyn RtpOutput,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            let frame = match self.source.next_frame().await {
                Some(frame) => frame,
                None => return false,
            };
            if frame.data.is_empty() {
                return true;
            }

            let header_len = frame.au_header.as_ref().map_or(0, Vec::len);
            let max_data = RTP_MAX_PAYLOAD_SIZE.saturating_sub(header_len);
            if max_data == 0 {
                return false;
            }

            let mut offset = 0;
            let frame_timestamp = self.packet.timestamp;
            let sent_at = Instant::now();
            loop {
                let end = (offset + max_data).min(frame.data.len());
                let last = end == frame.data.len();

                self.packet.payload.clear();
                if let Some(header) = &frame.au_header {
                    self.packet.payload.extend_from_slice(header);
                }
                self.packet
                    .payload
                    .extend_from_slice(&frame.data[offset..end]);

                // AAC: marker 在 AU 最后一个分片；G.711: 只在新 talkspurt 首包。
                self.packet.marker = if frame.au_header.is_some() {
                    last
                } else {
                    self.first_packet
                };

                if self.packet.write_to(out).is_err() {
                    return false;
                }
                self.packets = self.packets.wrapping_add(1);
                self.octets = self.octets.wrapping_add(self.packet.payload.len() as u32);
                self.packet.sequence_number = self.packet.sequence_number.wrapping_add(1);

                offset = end;
                if last {
                    break;
                }
            }

            self.last_rtp = frame_timestamp;
            self.last_sent = Some(sent_at);
            self.packet.timestamp = self.packet.timestamp.wrapping_add(frame.samples);
            self.first_packet = false;

            // 每 500 包打一次进度，确认循环后仍在持续发送。
            if self.packets.is_multiple_of(500) {
                log::debug!(
                    "audio: sent {} packets, rtp timestamp {}",
                    self.packets,
                    self.packet.timestamp
                );
            }
            true
        })
    }

    fn frame_duration(&self) -> Duration {
        self.source.info().frame_duration()
    }

    fn clock_rate(&self) -> u32 {
        self.source.info().clock_rate
    }

    fn ssrc(&self) -> u32 {
        self.packet.ssrc
    }

    fn stats(&self) -> RtpStats {
        RtpStats {
            packets: self.packets,
            octets: self.octets,
            timestamp: self.packet.timestamp,
            last_rtp: self.last_rtp,
            last_sent: self.last_sent,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{AudioCodec, AudioFrame, AudioTrackInfo};
    use crate::rtp::rtp_packet::PacketBuffer;

    struct FakeSource {
        frames: Vec<AudioFrame>,
        info: AudioTrackInfo,
    }

    impl AudioSource for FakeSource {
        fn info(&self) -> &AudioTrackInfo {
            &self.info
        }

        fn next_frame(&mut self) -> Pin<Box<dyn Future<Output = Option<AudioFrame>> + Send + '_>> {
            Box::pin(async move {
                if self.frames.is_empty() {
                    None
                } else {
                    Some(self.frames.remove(0))
                }
            })
        }
    }

    fn g711_info() -> AudioTrackInfo {
        AudioTrackInfo {
            codec: AudioCodec::Pcma,
            payload_type: 8,
            clock_rate: 8000,
            channels: 1,
            samples_per_frame: 160,
            fmtp: None,
        }
    }

    fn parse_packets(buf: &PacketBuffer) -> Vec<(bool, u16, u32, Vec<u8>)> {
        buf.packets()
            .map(|pkt| {
                (
                    pkt[1] & 0x80 != 0,
                    u16::from_be_bytes([pkt[2], pkt[3]]),
                    u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]),
                    pkt[12..].to_vec(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn g711_one_packet_per_20ms_and_timestamp_step() {
        let source = FakeSource {
            frames: vec![
                AudioFrame {
                    data: vec![0xD5; 160],
                    samples: 160,
                    au_header: None,
                },
                AudioFrame {
                    data: vec![0xD5; 160],
                    samples: 160,
                    au_header: None,
                },
            ],
            info: g711_info(),
        };
        let mut sink = RtpSinkAudio::new(Box::new(source), 1);
        let mut buf = PacketBuffer::new();
        assert!(sink.handle_next(&mut buf).await);
        assert!(sink.handle_next(&mut buf).await);

        let frames = parse_packets(&buf);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].1, 0);
        assert_eq!(frames[0].2, 0);
        assert!(frames[0].0); // 首个 talkspurt 包 marker=1
        assert_eq!(frames[1].1, 1);
        assert_eq!(frames[1].2, 160);
        assert!(!frames[1].0);

        let stats = sink.stats();
        assert_eq!(stats.timestamp, 320); // 下一个包
        assert_eq!(stats.last_rtp, 160); // 最近一次实际发包
        assert!(stats.last_sent.is_some());
    }

    #[tokio::test]
    async fn aac_adds_au_header_and_fragments() {
        let info = AudioTrackInfo {
            codec: AudioCodec::Aac,
            payload_type: 97,
            clock_rate: 44100,
            channels: 2,
            samples_per_frame: 1024,
            fmtp: None,
        };
        let source = FakeSource {
            frames: vec![AudioFrame {
                data: vec![0x55; RTP_MAX_PAYLOAD_SIZE + 100],
                samples: 1024,
                au_header: Some(vec![0x00, 0x10, 0x03, 0x20]),
            }],
            info,
        };
        let mut sink = RtpSinkAudio::new(Box::new(source), 1);
        let mut buf = PacketBuffer::new();
        assert!(sink.handle_next(&mut buf).await);

        let frames = parse_packets(&buf);
        assert_eq!(frames.len(), 2);
        assert_eq!(&frames[0].3[0..4], &[0x00, 0x10, 0x03, 0x20]);
        assert_eq!(frames[0].2, frames[1].2);
        assert!(!frames[0].0);
        assert!(frames[1].0);
    }
}

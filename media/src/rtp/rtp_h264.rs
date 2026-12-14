use crate::codec::au::{AccessUnit, AuIterator, Codec, NaluSource, MAX_START_SKIP_AUS};
use crate::codec::parse::NaluIterator;
use crate::codec::sps::FrameRate;
use crate::rtp::rtp_packet::RtpPacket;
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use super::rtp_packet::{RtpOutput, RtpSink, RtpStats, RTP_MAX_PAYLOAD_SIZE};

const NALU_HEADER_SIZE: usize = 1;

pub struct RtpSinkH264 {
    clock_rate: u32,
    frame_rate: FrameRate,
    packet: RtpPacket,
    /// 码流文件路径。AU 迭代器首次播放时用 `tokio::fs::File` 流式打开。
    path: Arc<String>,
    /// PS 等容器解复用出的 NALU 源；`Some` 时不再打开 `path`。
    source: Option<Box<dyn NaluSource>>,
    infinite: bool,
    /// 惰性打开的 AU 迭代器，起播时跳到第一个 IDR。
    au_iter: Option<AuIterator<Box<dyn NaluSource>>>,
    /// `skip_to_first_idr` 找到的 IDR，先于迭代器剩余部分发送。
    pending: Option<AccessUnit>,
    packets: u32,
    octets: u32,
    last_rtp: u32,
    last_sent: Option<Instant>,
    /// RTP 时间戳的精确分数累加器（分子），含义同 `RtpSinkH265`。
    timestamp_acc: u64,
}

impl RtpSinkH264 {
    pub fn new(
        path: Arc<String>,
        payload_type: u8,
        clock_rate: u32,
        frame_rate: FrameRate,
        ssrc: u32,
        infinite: bool,
    ) -> Self {
        Self::build(
            path,
            None,
            payload_type,
            clock_rate,
            frame_rate,
            ssrc,
            infinite,
        )
    }

    /// 从 PS 解复用等自定义 NALU 源构造；循环/回卷由 source 自己负责。
    pub fn from_source(
        source: Box<dyn NaluSource>,
        payload_type: u8,
        clock_rate: u32,
        frame_rate: FrameRate,
        ssrc: u32,
    ) -> Self {
        Self::build(
            Arc::new(String::new()),
            Some(source),
            payload_type,
            clock_rate,
            frame_rate,
            ssrc,
            false,
        )
    }

    fn build(
        path: Arc<String>,
        source: Option<Box<dyn NaluSource>>,
        payload_type: u8,
        clock_rate: u32,
        frame_rate: FrameRate,
        ssrc: u32,
        infinite: bool,
    ) -> Self {
        let sequence_number = 0;
        let timestamp: u32 = 0;
        let packet = RtpPacket::new(payload_type, sequence_number, timestamp, ssrc, false);
        RtpSinkH264 {
            clock_rate,
            frame_rate,
            packet,
            path,
            source,
            infinite,
            au_iter: None,
            pending: None,
            packets: 0,
            octets: 0,
            last_rtp: 0,
            last_sent: None,
            timestamp_acc: 0,
        }
    }

    /// 首次播放时流式打开文件并跳到第一个 IDR。
    ///
    /// 返回 `false` 表示文件打不开或读取失败，调用方应停止该轨道。
    async fn ensure_started(&mut self) -> bool {
        if self.au_iter.is_some() {
            return true;
        }

        let mut iter = match self.get_au_iter().await {
            Ok(iter) => iter,
            Err(error) => {
                log::error!("open video stream failed: {error}");
                return false;
            }
        };
        let (first, skipped) = match iter.skip_to_first_idr(MAX_START_SKIP_AUS).await {
            Ok(result) => result,
            Err(error) => {
                log::error!("read video stream failed: {error}");
                return false;
            }
        };
        if skipped > 0 {
            log::debug!("skipped {} AU(s) before the first IDR", skipped);
        }
        if first.is_none() && skipped >= MAX_START_SKIP_AUS {
            log::debug!(
                "no IDR in the first {} AUs, start from current position",
                MAX_START_SKIP_AUS
            );
        }
        self.pending = first;
        self.au_iter = Some(iter);
        true
    }

    /// 写完一个 RTP 包后更新 RTCP 统计。
    fn record_packet(&mut self) {
        self.packets = self.packets.wrapping_add(1);
        self.octets = self.octets.wrapping_add(self.packet.payload.len() as u32);
    }

    /// 发送一个 NALU。返回 `false` 表示写出失败（调用方应停止发送）。
    ///
    /// `last_of_au` 表示它是当前 AU 的最后一个 NALU, marker 只会打在它的
    /// 最后一个 RTP 包上; 同一 AU 内其它包(包括参数集) marker 都为 0.
    fn send_nalu(&mut self, nalu: &[u8], last_of_au: bool, out: &mut dyn RtpOutput) -> bool {
        if nalu.is_empty() {
            return true;
        }

        let nalu_type = nalu[0];

        if nalu.len() <= RTP_MAX_PAYLOAD_SIZE {
            self.packet.payload.extend_from_slice(nalu);
            self.packet.marker = last_of_au;
            if self.packet.write_to(out).is_err() {
                return false;
            }
            self.record_packet();

            self.packet.payload.clear();
            self.packet.sequence_number = self.packet.sequence_number.wrapping_add(1);
            return true;
        }

        // FU-A 分片: 每个 RTP 包的数据不超过 RTP_MAX_PAYLOAD_SIZE - FU 头长度
        let max_frag = RTP_MAX_PAYLOAD_SIZE - 2; // FU indicator + FU header
        let mut pos = NALU_HEADER_SIZE; // 跳过原始 NAL header
        let mut first = true;

        while pos < nalu.len() {
            let end = (pos + max_frag).min(nalu.len());
            let last = end == nalu.len();

            // FU indicator: 保留 F/NRI, Type = 28
            self.packet.payload.push((nalu_type & 0xE0) | 28);
            // FU header: S/E + 原始 NAL type
            let mut fu_header = nalu_type & 0x1F;
            if first {
                fu_header |= 0x80; // start
            }
            if last {
                fu_header |= 0x40; // end
            }
            self.packet.payload.push(fu_header);

            self.packet.marker = last && last_of_au;
            self.packet.payload.extend_from_slice(&nalu[pos..end]);

            if self.packet.write_to(out).is_err() {
                return false;
            }
            self.record_packet();
            self.packet.payload.clear();
            self.packet.sequence_number = self.packet.sequence_number.wrapping_add(1);

            pos = end;
            first = false;
        }
        true
    }
}

// STAP-A header for H264
// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
// |STAP-A NAL HDR |         NALU 1 Size           | NALU 1 HDR    |
// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
// |                         NALU 1 Data                           |
// :                                                               :
// +               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
// |               | NALU 2 Size                   | NALU 2 HDR    |
// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
// |                         NALU 2 Data                           |
// :                                                               :
// |                               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
// |                               :...OPTIONAL RTP padding        |
// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//
// FU-A header for H264
// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
// | FU indicator  |   FU header   |                               |
// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
// |F|NRI|  Type   |S|E|R|  Type   |                               |
impl RtpSinkH264 {
    /// 发送一个 AU 的所有 NAL。返回 `false` 表示写出失败。
    ///
    /// 同一个 AU 内的 NAL/FU 共用一个 RTP 时间戳，marker 只打在最后一个包上。
    pub fn handle_au(&mut self, au: &AccessUnit, out: &mut dyn RtpOutput) -> bool {
        if au.is_empty() {
            return true;
        }

        let au_timestamp = self.packet.timestamp;
        let sent_at = Instant::now();
        let last_idx = au.nalus.len() - 1;
        for (i, nalu) in au.nalus.iter().enumerate() {
            if !self.send_nalu(nalu, i == last_idx, out) {
                return false;
            }
        }

        // 记录最近一次实际发包的 (Instant, RTP)，供 RTCP SR 外推。
        self.last_rtp = au_timestamp;
        self.last_sent = Some(sent_at);

        // RTP 时间戳按 AU(帧) 递增, 同一 AU 内所有 NAL / FU 分片共用。
        // 分数累加保持精确时钟率, 见 `RtpSinkH265::handle_au` 的说明。
        self.timestamp_acc = self
            .timestamp_acc
            .wrapping_add(self.clock_rate as u64 * self.frame_rate.den as u64);
        self.packet.timestamp = (self.timestamp_acc / self.frame_rate.num as u64) as u32;
        true
    }

    async fn get_au_iter(&mut self) -> io::Result<AuIterator<Box<dyn NaluSource>>> {
        let source: Box<dyn NaluSource> = match self.source.take() {
            Some(source) => source,
            None => Box::new(NaluIterator::open(self.path.as_str(), self.infinite).await?),
        };
        Ok(AuIterator::new(source, Codec::H264))
    }
}

impl RtpSink for RtpSinkH264 {
    fn handle_next<'a>(
        &'a mut self,
        out: &'a mut dyn RtpOutput,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            if !self.ensure_started().await {
                return false;
            }
            if let Some(au) = self.pending.take() {
                return self.handle_au(&au, out);
            }

            let next = match self.au_iter.as_mut() {
                Some(iter) => iter.next_au().await,
                None => return false,
            };
            match next {
                Ok(Some(au)) => self.handle_au(&au, out),
                Ok(None) => false,
                Err(error) => {
                    log::error!("read video stream failed: {error}");
                    false
                }
            }
        })
    }

    fn frame_duration(&self) -> Duration {
        self.frame_rate.duration()
    }

    fn clock_rate(&self) -> u32 {
        self.clock_rate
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
    use crate::rtp::rtp_packet::PacketBuffer;

    fn sink() -> RtpSinkH264 {
        RtpSinkH264::new(
            Arc::new(String::new()),
            96,
            90000,
            FrameRate::default(),
            1,
            false,
        )
    }

    /// 解析裸 RTP 包, 返回 (marker, seq, timestamp, payload)
    fn parse_packets(buf: &PacketBuffer) -> Vec<(bool, u16, u32, Vec<u8>)> {
        buf.packets()
            .map(|pkt| {
                let marker = pkt[1] & 0x80 != 0;
                let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
                let ts = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
                (marker, seq, ts, pkt[12..].to_vec())
            })
            .collect()
    }

    #[test]
    fn one_timestamp_per_au_and_marker_on_last_packet() {
        let mut sink = sink();
        let mut buf = PacketBuffer::new();

        let au1 = AccessUnit {
            nalus: vec![
                vec![0x67, 0x42],       // SPS
                vec![0x65, 0x80, 0x01], // IDR 第一片
                vec![0x65, 0x00, 0x02], // IDR 第二片
            ],
            ..Default::default()
        };
        sink.handle_au(&au1, &mut buf);

        let pkts = parse_packets(&buf);
        assert_eq!(pkts.len(), 3);
        assert!(pkts.iter().all(|(_, _, ts, _)| *ts == 0));
        assert!(!pkts[0].0);
        assert!(!pkts[1].0);
        assert!(pkts[2].0);

        buf.clear();
        let au2 = AccessUnit {
            nalus: vec![vec![0x41, 0x80, 0x03]], // P
            ..Default::default()
        };
        sink.handle_au(&au2, &mut buf);

        let pkts = parse_packets(&buf);
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].2, 3600);
        assert!(pkts[0].0);
    }

    #[test]
    fn stats_track_packets_octets_and_timestamp() {
        let mut sink = sink();
        let mut buf = PacketBuffer::new();
        sink.handle_au(
            &AccessUnit {
                nalus: vec![vec![0x67, 0x42], vec![0x65, 0x80, 0x01]],
                ..Default::default()
            },
            &mut buf,
        );

        let stats = sink.stats();
        assert_eq!(stats.packets, 2);
        // payload 不含 RTP 头
        assert_eq!(stats.octets, 2 + 3);
        // SR 用的是下一个包的媒体时刻
        assert_eq!(stats.timestamp, 3600);
        // 最近一次实际发包的锚点
        assert_eq!(stats.last_rtp, 0);
        assert!(stats.last_sent.is_some());
    }

    #[test]
    fn fu_a_handles_boundary_sizes() {
        for size in [1401usize, 2800, 2801] {
            let mut sink = sink();
            let mut buf = PacketBuffer::new();
            let mut nalu = vec![0x65];
            nalu.resize(size, 0x11);

            sink.handle_au(
                &AccessUnit {
                    nalus: vec![nalu],
                    ..Default::default()
                },
                &mut buf,
            );

            let pkts = parse_packets(&buf);
            assert!(pkts.len() >= 2);
            assert_eq!(pkts[0].3[0], 0x7c); // FU-A indicator
            assert!(pkts[0].3[1] & 0x80 != 0); // start
            assert!(pkts.last().unwrap().3[1] & 0x40 != 0); // end
            assert!(pkts.last().unwrap().0); // marker on last fragment
        }
    }
}

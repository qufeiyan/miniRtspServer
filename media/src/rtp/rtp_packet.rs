use std::future::Future;
use std::io::{self, Result, Write};
use std::pin::Pin;
use std::time::{Duration, Instant};

/// RTP 固定头长度：V/P/X/CC + M/PT + seq + timestamp + SSRC。
pub const RTP_HEADER_SIZE: usize = 12;

/// 单个 RTP 包 payload 的上限（不含 12 字节 RTP 头）。
///
/// 1400 是保守值：以太网 MTU 1500 − IPv4 头 20 − UDP 头 8 = 1472，
/// 再减 RTP 头 12 后理论上限是 1460；这里留 60 字节余量给 IP 选项、
/// PPPoE/VPN 等额外封装。它不是路径 MTU 探测结果，IPv6 最小 MTU
/// （1280）下仍可能偏大。
pub const RTP_MAX_PAYLOAD_SIZE: usize = 1400;

/// 单个 RTP 包（payload + 固定头）的大小上限，用于估算写队列内存。
pub const RTP_MAX_PACKET_SIZE: usize = RTP_MAX_PAYLOAD_SIZE + RTP_HEADER_SIZE;

#[derive(Debug, Clone)]
pub struct RtpPacket {
    version: u8,
    padding: bool,
    extension: bool,
    csrc_count: u8,
    pub marker: bool,
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: Vec<u8>,
}

impl RtpPacket {
    pub fn new(
        payload_type: u8,
        sequence_number: u16,
        timestamp: u32,
        ssrc: u32,
        marker: bool,
    ) -> Self {
        let version = 2;
        let padding = false;
        let extension = false;
        let csrc_count = 0;
        RtpPacket {
            version,
            padding,
            extension,
            csrc_count,
            marker,
            payload_type,
            sequence_number,
            timestamp,
            ssrc,
            payload: Vec::new(),
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        let first_byte = (self.version << 6)
            | ((self.padding as u8) << 5)
            | ((self.extension as u8) << 4)
            | self.csrc_count;
        let second_byte = ((self.marker as u8) << 7) | self.payload_type;
        bytes.push(first_byte);

        bytes.push(second_byte);
        bytes.extend(&self.sequence_number.to_be_bytes());
        bytes.extend(&self.timestamp.to_be_bytes());
        bytes.extend(&self.ssrc.to_be_bytes());
        bytes.extend(&*self.payload);
        bytes
    }

    /// 输出一个裸 RTP 包；是否加 `$` interleaved 头由输出目标决定。
    pub fn write_to(&self, out: &mut dyn RtpOutput) -> Result<()> {
        out.write_packet(&self.to_bytes())
    }
}

/// RTP 包的输出目标。
///
/// sink 只产生裸 RTP 包：
/// - TCP 用 `InterleavedOutput` 加 `$ <channel> <len16>` 头；
/// - UDP 用 `PacketBuffer` 收集后逐包 `send_to`。
///
/// 这样 UDP 路径不会先拼一个 `$` 帧再把它拆掉。
pub trait RtpOutput: Send {
    fn write_packet(&mut self, packet: &[u8]) -> Result<()>;
}

/// 收集裸 RTP 包。`data` + `spans` 避免每个包单独分配。
#[derive(Default)]
pub struct PacketBuffer {
    data: Vec<u8>,
    spans: Vec<(usize, usize)>,
}

impl PacketBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.data.clear();
        self.spans.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// 按发送顺序迭代每个裸 RTP 包。
    pub fn packets(&self) -> impl Iterator<Item = &[u8]> {
        self.spans
            .iter()
            .map(|&(offset, len)| &self.data[offset..offset + len])
    }
}

impl RtpOutput for PacketBuffer {
    fn write_packet(&mut self, packet: &[u8]) -> Result<()> {
        self.spans.push((self.data.len(), packet.len()));
        self.data.extend_from_slice(packet);
        Ok(())
    }
}

/// RTSP TCP interleaved 输出：`$ <channel> <len16> <rtp packet>`。
pub struct InterleavedOutput<'a, W: Write + Send + ?Sized> {
    channel: u8,
    writer: &'a mut W,
}

impl<'a, W: Write + Send + ?Sized> InterleavedOutput<'a, W> {
    pub fn new(channel: u8, writer: &'a mut W) -> Self {
        Self { channel, writer }
    }
}

impl<W: Write + Send + ?Sized> RtpOutput for InterleavedOutput<'_, W> {
    fn write_packet(&mut self, packet: &[u8]) -> Result<()> {
        // interleaved 头的长度字段是 16 位；超出时宁可报错也不要静默截断。
        let len = u16::try_from(packet.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "RTP packet too large for interleaved framing",
            )
        })?;
        self.writer.write_all(&[
            0x24,
            self.channel,
            ((len >> 8) & 0xFF) as u8,
            (len & 0xFF) as u8,
        ])?;
        self.writer.write_all(packet)
    }
}

/// RTCP SR 需要的发送统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RtpStats {
    /// 已发送的 RTP 包数。
    pub packets: u32,
    /// 已发送的 RTP payload 字节数（不含 RTP 头）。
    pub octets: u32,
    /// 下一个要用的 RTP 时间戳。
    pub timestamp: u32,
    /// 最近一次实际发送的 RTP 时间戳。
    pub last_rtp: u32,
    /// 最近一次实际发送的时刻；None 表示还没发过包。
    pub last_sent: Option<Instant>,
}

impl RtpStats {
    /// 把最近一次发包的 `(Instant, RTP)` 外推到 `now`。
    ///
    /// RTCP SR 要求 NTP 与 RTP 对应同一时刻。sink 只在发送帧时更新
    /// `last_sent`，所以这里按 clock_rate 把 RTP 往前推：
    ///
    /// ```text
    /// rtp_now = last_rtp + (now - last_sent) * clock_rate
    /// ```
    ///
    /// 超过 1 秒没发包说明该 track 已经停发，不再外推，避免 SR 的时间戳
    /// 越跑越远。
    pub fn rtp_at(&self, clock_rate: u32, now: Instant) -> u32 {
        match self.last_sent {
            Some(sent_at) if self.packets > 0 => {
                let elapsed = now.saturating_duration_since(sent_at);
                if elapsed > Duration::from_secs(1) {
                    self.last_rtp
                } else {
                    let delta = (elapsed.as_secs_f64() * clock_rate as f64) as u32;
                    self.last_rtp.wrapping_add(delta)
                }
            }
            // 还没开始发包时，timestamp 就是首包的 RTP 时间戳。
            _ => self.timestamp,
        }
    }
}

/// 一路媒体的 RTP 打包器。
///
/// 视频和音频统一成“一次产出下一帧”的拉模型：sink 自己持有媒体源
/// （文件 AU 迭代器 / 音频源），发送任务只负责按 `frame_duration()`
/// 节流、把包写出去。
pub trait RtpSink: Send {
    /// 产出下一帧的 RTP 包（一帧可能拆成多个包）。
    ///
    /// 返回 `false` 表示媒体源已经结束或读取失败。媒体源是流式文件读取，
    /// 所以返回一个 boxed future（保持 `Box<dyn RtpSink>` 可用）。
    fn handle_next<'a>(
        &'a mut self,
        out: &'a mut dyn RtpOutput,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
    /// 一帧的播放时长，发送任务用它设置 ticker。
    fn frame_duration(&self) -> Duration;
    /// RTP 时钟频率，RTCP SR 外推用。
    fn clock_rate(&self) -> u32;
    /// SSRC，RTCP SR / BYE 用。
    fn ssrc(&self) -> u32;
    /// 当前计数器，用于生成 RTCP SR。
    fn stats(&self) -> RtpStats;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_buffer_keeps_packet_boundaries() {
        let mut buf = PacketBuffer::new();
        buf.write_packet(&[1, 2]).unwrap();
        buf.write_packet(&[3, 4, 5]).unwrap();

        let packets: Vec<&[u8]> = buf.packets().collect();
        assert_eq!(packets, vec![&[1u8, 2][..], &[3u8, 4, 5][..]]);
        assert!(!buf.is_empty());

        buf.clear();
        assert!(buf.is_empty());
        assert_eq!(buf.packets().count(), 0);
    }

    #[test]
    fn interleaved_output_prefixes_channel_and_length() {
        let mut buf = Vec::new();
        {
            let mut out = InterleavedOutput::new(3, &mut buf);
            out.write_packet(&[1, 2, 3, 4]).unwrap();
        }
        assert_eq!(buf, vec![0x24, 3, 0x00, 0x04, 1, 2, 3, 4]);
    }

    #[test]
    fn rtp_at_extrapolates_from_last_sent_packet() {
        let now = Instant::now();
        let stats = RtpStats {
            packets: 10,
            last_rtp: 9000,
            last_sent: Some(now - Duration::from_millis(40)),
            ..Default::default()
        };

        // 40ms * 90000 = 3600
        let rtp = stats.rtp_at(90000, now);
        assert!((9000 + 3599..=9000 + 3601).contains(&rtp), "rtp = {rtp}");
    }

    #[test]
    fn rtp_at_does_not_extrapolate_stale_or_empty_stats() {
        let now = Instant::now();

        let stale = RtpStats {
            packets: 10,
            last_rtp: 500,
            last_sent: Some(now - Duration::from_secs(3)),
            ..Default::default()
        };
        assert_eq!(stale.rtp_at(90000, now), 500);

        // 还没发过包时返回首包时间戳。
        let empty = RtpStats {
            timestamp: 42,
            ..Default::default()
        };
        assert_eq!(empty.rtp_at(90000, now), 42);
    }
}

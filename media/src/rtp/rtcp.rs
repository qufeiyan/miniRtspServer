//! 最小 RTCP 发送端：SR + SDES(CNAME)，以及 TEARDOWN 用的 BYE。
//!
//! 只做发送端需要的事情，不解析客户端发来的 RR/SDES。参考 RFC 3550：
//!
//! ```text
//! SR:   V=2 P=0 RC=0 | PT=200 | length | SSRC
//!       NTP msw | NTP lsw | RTP timestamp
//!       packet count | octet count
//!
//! SDES: V=2 P=0 RC=1 | PT=202 | length
//!       SSRC | CNAME(1) | len | text | 0x00 | padding to 4-byte boundary
//! ```

use std::time::{SystemTime, UNIX_EPOCH};

pub const PT_SR: u8 = 200;
pub const PT_SDES: u8 = 202;
pub const PT_BYE: u8 = 203;

/// SDES item type: CNAME。
const SDES_CNAME: u8 = 1;

/// NTP 纪元（1900-01-01）与 Unix 纪元之间的秒数差。
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SenderReport {
    pub ssrc: u32,
    pub ntp_sec: u32,
    pub ntp_frac: u32,
    /// 该 SR 对应的 RTP 时间戳（与 NTP 同一时刻）。
    pub rtp_timestamp: u32,
    pub packet_count: u32,
    /// RTP payload 字节数，不含 RTP 头。
    pub octet_count: u32,
}

/// 把系统时间转成 NTP 的 32.32 定点数。
pub fn ntp_timestamp(now: SystemTime) -> (u32, u32) {
    let since_epoch = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since_epoch.as_secs() + NTP_UNIX_OFFSET;
    let frac = ((since_epoch.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (secs as u32, frac as u32)
}

/// 28 字节的 Sender Report。
pub fn sender_report(sr: &SenderReport) -> Vec<u8> {
    let mut out = Vec::with_capacity(28);
    out.push(0x80); // V=2, P=0, RC=0
    out.push(PT_SR);
    out.extend_from_slice(&6u16.to_be_bytes()); // length = 28/4 - 1
    out.extend_from_slice(&sr.ssrc.to_be_bytes());
    out.extend_from_slice(&sr.ntp_sec.to_be_bytes());
    out.extend_from_slice(&sr.ntp_frac.to_be_bytes());
    out.extend_from_slice(&sr.rtp_timestamp.to_be_bytes());
    out.extend_from_slice(&sr.packet_count.to_be_bytes());
    out.extend_from_slice(&sr.octet_count.to_be_bytes());
    out
}

/// 单 chunk 的 SDES(CNAME)。
pub fn sdes_cname(ssrc: u32, cname: &str) -> Vec<u8> {
    let name = cname.as_bytes();
    let mut chunk = Vec::with_capacity(6 + name.len() + 3);
    chunk.extend_from_slice(&ssrc.to_be_bytes());
    chunk.push(SDES_CNAME);
    chunk.push(name.len().min(255) as u8);
    chunk.extend_from_slice(&name[..name.len().min(255)]);
    chunk.push(0); // item 结束
    while chunk.len() % 4 != 0 {
        chunk.push(0);
    }

    let mut out = Vec::with_capacity(4 + chunk.len());
    out.push(0x81); // V=2, P=0, RC=1
    out.push(PT_SDES);
    let length = (4 + chunk.len()) / 4 - 1;
    out.extend_from_slice(&(length as u16).to_be_bytes());
    out.extend_from_slice(&chunk);
    out
}

pub fn bye(ssrcs: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + ssrcs.len() * 4);
    out.push(0x80 | (ssrcs.len().min(31) as u8));
    out.push(PT_BYE);
    out.extend_from_slice(&(ssrcs.len() as u16).to_be_bytes());
    for ssrc in ssrcs {
        out.extend_from_slice(&ssrc.to_be_bytes());
    }
    out
}

/// 一条流的 compound RTCP：SR 后面必须跟 SDES(CNAME)。
pub fn compound_sr(sr: &SenderReport, cname: &str) -> Vec<u8> {
    let mut out = sender_report(sr);
    out.extend_from_slice(&sdes_cname(sr.ssrc, cname));
    out
}

/// 把 compound RTCP 包成 RTSP interleaved 帧，用于 TCP 传输。
pub fn interleaved(channel: u8, packet: &[u8]) -> Vec<u8> {
    let len = packet.len() as u16;
    let mut out = Vec::with_capacity(4 + packet.len());
    out.push(0x24);
    out.push(channel);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(packet);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_report_layout() {
        let sr = SenderReport {
            ssrc: 0x1234_5678,
            ntp_sec: 0xAABB_CCDD,
            ntp_frac: 0x1122_3344,
            rtp_timestamp: 90000,
            packet_count: 25,
            octet_count: 40000,
        };
        let bytes = sender_report(&sr);
        assert_eq!(bytes.len(), 28);
        assert_eq!(bytes[0], 0x80);
        assert_eq!(bytes[1], PT_SR);
        assert_eq!(&bytes[2..4], &6u16.to_be_bytes());
        assert_eq!(&bytes[4..8], &sr.ssrc.to_be_bytes());
        assert_eq!(&bytes[8..12], &sr.ntp_sec.to_be_bytes());
        assert_eq!(&bytes[12..16], &sr.ntp_frac.to_be_bytes());
        assert_eq!(&bytes[16..20], &90000u32.to_be_bytes());
        assert_eq!(&bytes[20..24], &25u32.to_be_bytes());
        assert_eq!(&bytes[24..28], &40000u32.to_be_bytes());
    }

    #[test]
    fn sdes_is_padded_and_has_length_field() {
        let bytes = sdes_cname(42, "miniRtspServer");
        assert_eq!(bytes[0], 0x81);
        assert_eq!(bytes[1], PT_SDES);
        assert_eq!(bytes.len() % 4, 0);
        let length = u16::from_be_bytes([bytes[2], bytes[3]]) as usize;
        assert_eq!(bytes.len(), (length + 1) * 4);
        assert_eq!(&bytes[4..8], &42u32.to_be_bytes());
        assert_eq!(bytes[8], SDES_CNAME);
        assert_eq!(bytes[9] as usize, "miniRtspServer".len());
    }

    #[test]
    fn sdes_pads_short_cname_to_word_boundary() {
        let bytes = sdes_cname(1, "ab");
        assert_eq!(bytes.len() % 4, 0);
        // 4 字节头 + ssrc 4 + type/len 2 + name 2 + 结束 0 + 填充 1 = 13 -> 16
        assert_eq!(bytes.len(), 16);
    }

    #[test]
    fn bye_lists_ssrc() {
        let bytes = bye(&[7]);
        assert_eq!(bytes.len(), 8);
        assert_eq!(bytes[0], 0x81);
        assert_eq!(bytes[1], PT_BYE);
        assert_eq!(&bytes[2..4], &1u16.to_be_bytes());
        assert_eq!(&bytes[4..8], &7u32.to_be_bytes());
    }

    #[test]
    fn compound_starts_with_sr_and_ends_with_sdes() {
        let sr = SenderReport {
            ssrc: 9,
            ..Default::default()
        };
        let bytes = compound_sr(&sr, "cname");
        assert_eq!(bytes[1], PT_SR);
        assert_eq!(bytes[28 + 1], PT_SDES);
    }

    #[test]
    fn interleaved_header_carries_channel_and_length() {
        let bytes = interleaved(3, &[1, 2, 3, 4]);
        assert_eq!(bytes, vec![0x24, 3, 0x00, 0x04, 1, 2, 3, 4]);
    }

    #[test]
    fn ntp_offset_matches_unix_epoch() {
        let t = UNIX_EPOCH + std::time::Duration::from_secs(1);
        let (sec, frac) = ntp_timestamp(t);
        assert_eq!(sec, NTP_UNIX_OFFSET as u32 + 1);
        assert_eq!(frac, 0);
    }
}

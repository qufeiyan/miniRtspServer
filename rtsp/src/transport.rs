//! RTSP `Transport` 头解析与 UDP 端口分配。

use std::io;
use std::net::UdpSocket as StdUdpSocket;
use std::sync::Arc;

use media::session::TrackTransport;
use tokio::net::UdpSocket;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedTransport {
    Tcp {
        rtp_channel: u8,
        rtcp_channel: u8,
    },
    Udp {
        client_rtp_port: u16,
        client_rtcp_port: u16,
    },
}

/// 解析 `Transport: RTP/AVP;unicast;client_port=8000-8001` 或
/// `RTP/AVP/TCP;unicast;interleaved=0-1`。
pub fn parse_transport(value: &str) -> Option<ParsedTransport> {
    let lower = value.to_ascii_lowercase();
    if lower.contains("multicast") {
        return None;
    }

    if lower.contains("rtp/avp/tcp") || lower.contains("interleaved=") {
        let (rtp_channel, rtcp_channel) =
            parse_pair_u8(&lower, "interleaved=").unwrap_or((0, 1));
        return Some(ParsedTransport::Tcp {
            rtp_channel,
            rtcp_channel,
        });
    }

    if lower.contains("rtp/avp") {
        let (client_rtp_port, client_rtcp_port) = parse_pair_u16(&lower, "client_port=")?;
        if client_rtp_port == 0 {
            return None;
        }
        return Some(ParsedTransport::Udp {
            client_rtp_port,
            client_rtcp_port,
        });
    }

    None
}

fn parse_pair_u8(value: &str, key: &str) -> Option<(u8, u8)> {
    let start = value.find(key)? + key.len();
    let rest = &value[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '-')
        .unwrap_or(rest.len());
    let pair = &rest[..end];

    let mut parts = pair.split('-');
    let first: u8 = parts.next()?.parse().ok()?;
    let second: Option<u8> = parts.next().and_then(|p| p.parse().ok());
    Some((first, second.unwrap_or(first.saturating_add(1))))
}

fn parse_pair_u16(value: &str, key: &str) -> Option<(u16, u16)> {
    let start = value.find(key)? + key.len();
    let rest = &value[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '-')
        .unwrap_or(rest.len());
    let pair = &rest[..end];

    let mut parts = pair.split('-');
    let first: u16 = parts.next()?.parse().ok()?;
    let second: Option<u16> = parts.next().and_then(|p| p.parse().ok());
    Some((first, second.unwrap_or(first.saturating_add(1))))
}

/// 绑定一对相邻的 RTP/RTCP UDP 端口。
///
/// 先用阻塞 socket 绑定并 `set_nonblocking(true)`，再转成
/// `tokio::net::UdpSocket`，之后所有收发都是 async 的。
pub fn bind_udp_pair() -> io::Result<(UdpSocket, UdpSocket)> {
    for _ in 0..64 {
        let rtp = StdUdpSocket::bind(("0.0.0.0", 0))?;
        rtp.set_nonblocking(true)?;
        let port = rtp.local_addr()?.port();
        if port == u16::MAX {
            continue;
        }
        if let Ok(rtcp) = StdUdpSocket::bind(("0.0.0.0", port + 1)) {
            rtcp.set_nonblocking(true)?;
            return Ok((UdpSocket::from_std(rtp)?, UdpSocket::from_std(rtcp)?));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrNotAvailable,
        "no free UDP port pair",
    ))
}

pub fn build_udp_transport(
    client_rtp_port: u16,
    client_rtcp_port: u16,
) -> io::Result<TrackTransport> {
    let (rtp, rtcp) = bind_udp_pair()?;
    let server_rtp_port = rtp.local_addr()?.port();
    let server_rtcp_port = rtcp.local_addr()?.port();
    Ok(TrackTransport::Udp {
        client_rtp_port,
        client_rtcp_port,
        server_rtp_port,
        server_rtcp_port,
        rtp_socket: Arc::new(rtp),
        rtcp_socket: Arc::new(rtcp),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_udp_transport() {
        let parsed = parse_transport("RTP/AVP;unicast;client_port=5000-5001").unwrap();
        assert_eq!(
            parsed,
            ParsedTransport::Udp {
                client_rtp_port: 5000,
                client_rtcp_port: 5001
            }
        );
    }

    #[test]
    fn parses_tcp_interleaved() {
        let parsed =
            parse_transport("RTP/AVP/TCP;unicast;interleaved=2-3").unwrap();
        assert_eq!(
            parsed,
            ParsedTransport::Tcp {
                rtp_channel: 2,
                rtcp_channel: 3
            }
        );
    }

    #[test]
    fn rejects_multicast() {
        assert!(parse_transport("RTP/AVP;multicast;client_port=5000-5001").is_none());
    }

    #[tokio::test]
    async fn binds_adjacent_ports() {
        let (rtp, rtcp) = bind_udp_pair().unwrap();
        let a = rtp.local_addr().unwrap().port();
        let b = rtcp.local_addr().unwrap().port();
        assert_eq!(b, a + 1);
    }
}

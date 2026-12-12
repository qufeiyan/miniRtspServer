use std::sync::{Arc, Mutex};

use crate::{
    request::{RtspRequest, Url},
    response::RtspResponse,
};
use linked_hash_map::LinkedHashMap;
use media::{
    sdp::SDP,
    session::{Session, Track, TrackTransport},
};

use crate::transport::{build_udp_transport, parse_transport, ParsedTransport};

const USER_AGENT: &str = "rust rtsp-server";

pub trait Handler {
    fn handle(&mut self, req: &RtspRequest) -> RtspResponse<'_>;
}

pub struct OptionsHandler;
pub struct DescribeHandler {
    sdp: SDP,
}

impl DescribeHandler {
    pub fn new(sdp: SDP) -> Self {
        Self { sdp }
    }
}

pub struct SetupHandler<'a> {
    session: Arc<Mutex<Session<'a>>>,
}

fn header_value<'a>(req: &'a RtspRequest, name: &str) -> Option<&'a str> {
    req.headers.get(name).map(String::as_str).or_else(|| {
        req.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    })
}

/// 取 CSeq；缺失时用 "0"，避免旧代码的 `unwrap()` 在畸形请求上 panic。
fn cseq(req: &RtspRequest) -> String {
    header_value(req, "CSeq").unwrap_or("0").to_string()
}

impl<'a> SetupHandler<'a> {
    pub fn new(session: Arc<Mutex<Session<'a>>>) -> Self {
        Self { session }
    }
}
pub struct PlayHandler<'a> {
    session: Arc<Mutex<Session<'a>>>,
}

impl<'a> PlayHandler<'a> {
    pub fn new(session: Arc<Mutex<Session<'a>>>) -> Self {
        Self { session }
    }
}

pub struct TeardownHandler<'a> {
    session: Arc<Mutex<Session<'a>>>,
}

impl<'a> TeardownHandler<'a> {
    pub fn new(session: Arc<Mutex<Session<'a>>>) -> Self {
        Self { session }
    }
}

pub struct PauseHandler<'a> {
    session: Arc<Mutex<Session<'a>>>,
}

impl<'a> PauseHandler<'a> {
    pub fn new(session: Arc<Mutex<Session<'a>>>) -> Self {
        Self { session }
    }
}

/// 未实现的方法统一返回 501，而不是 panic。
pub struct NotSupportedHandler;

impl Handler for OptionsHandler {
    fn handle(&mut self, req: &RtspRequest) -> RtspResponse<'_> {
        let mut headers: LinkedHashMap<&str, String> = LinkedHashMap::new();

        // log::info!("{:#?}", req.headers);

        headers.insert("CSeq", cseq(req));
        headers.insert("User-Agent", "rtsp-server".to_owned());
        headers.insert(
            "Public",
            "OPTIONS, DESCRIBE, SETUP, PLAY, PAUSE, TEARDOWN".to_string(),
        );
        RtspResponse::new("200", Some(headers), None)
    }
}

impl Handler for DescribeHandler {
    fn handle(&mut self, req: &RtspRequest) -> RtspResponse<'_> {
        let mut headers: LinkedHashMap<&str, String> = LinkedHashMap::new();
        headers.insert("CSeq", cseq(req));
        headers.insert("User-Agent", "rust rtsp-server".to_string());
        headers.insert("Content-Type", "application/sdp".to_owned());
        // 相对 a=control 以 Content-Base 为基准解析。没有它，客户端会把
        // /live 当成文件路径，track 被解析到根目录下。
        if let Some(base) = content_base(req) {
            headers.insert("Content-Base", base);
        }

        let sdp_str: String = self.sdp.clone().into();
        // headers.insert("Content-Length", sdp.len().to_string());
        RtspResponse::new("200", Some(headers), Some(sdp_str))
    }
}

impl<'a> Handler for SetupHandler<'a> {
    fn handle(&mut self, req: &RtspRequest) -> RtspResponse<'_> {
        let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let timeout_secs = session.timeout().as_secs();

        // SETUP 的 URL 决定这是视频还是音频 track。
        // Url 目前只有一个变体，直接解构即可。
        let Url::Path(url) = &req.url;
        let track = match Track::from_url(url) {
            Some(track) => track,
            // 正常的 SETUP 必须指向 track1/track2，聚合 URL 不能直接 SETUP。
            None => return rtsp_error(req, "404"),
        };

        if track == Track::Audio && !session.has_audio() {
            return rtsp_error(req, "404");
        }

        // 记录客户端 SETUP 的 track URL, PLAY 的 RTP-Info 必须引用同一个 URL
        if !url.is_empty() {
            session.set_track_url(track, url.clone());
        }

        let transport_header = match header_value(req, "Transport") {
            Some(value) => value.to_string(),
            None => return rtsp_error(req, "461"),
        };
        let parsed = match parse_transport(&transport_header) {
            Some(parsed) => parsed,
            None => return rtsp_error(req, "461"),
        };

        let transport = match parsed {
            ParsedTransport::Tcp {
                rtp_channel,
                rtcp_channel,
            } => {
                // 客户端没指定 interleaved 时，按 track 分配不冲突的通道对。
                let explicit = transport_header
                    .to_ascii_lowercase()
                    .contains("interleaved=");
                let (rtp_channel, rtcp_channel) = if explicit {
                    (rtp_channel, rtcp_channel)
                } else if track == Track::Audio {
                    (2, 3)
                } else {
                    (0, 1)
                };
                TrackTransport::Tcp {
                    rtp_channel,
                    rtcp_channel,
                }
            }
            ParsedTransport::Udp {
                client_rtp_port,
                client_rtcp_port,
            } => match build_udp_transport(client_rtp_port, client_rtcp_port) {
                Ok(transport) => transport,
                Err(error) => {
                    log::error!("bind UDP transport failed: {}", error);
                    return rtsp_error(req, "500");
                }
            },
        };

        session.set_transport(track, transport.clone());

        let mut headers: LinkedHashMap<&str, String> = LinkedHashMap::new();
        let seq = header_value(req, "CSeq").unwrap_or("0");
        headers.insert("CSeq", seq.to_owned());
        headers.insert("User-Agent", USER_AGENT.to_string());

        // 始终回显服务端自己的 session id，只拼一次 timeout，
        // 不再把客户端传来的 `xxx;timeout=60` 再拼一次造成重复。
        headers.insert(
            "Session",
            format!("{};timeout={}", session.session_id, timeout_secs),
        );

        headers.insert("Transport", transport.header(session.ssrc(track)));

        //DATA
        RtspResponse::new("200", Some(headers), None)
    }
}

fn rtsp_error<'a>(req: &RtspRequest, status: &'a str) -> RtspResponse<'a> {
    let mut headers: LinkedHashMap<&str, String> = LinkedHashMap::new();
    let seq = header_value(req, "CSeq").unwrap_or("0");
    headers.insert("CSeq", seq.to_owned());
    headers.insert("User-Agent", USER_AGENT.to_string());
    RtspResponse::new(status, Some(headers), None)
}

/// 由 DESCRIBE 的请求 URL 拼出 Content-Base，统一以 `/` 结尾。
///
/// SDP 里的 `a=control:track1` 是相对路径，客户端会以 Content-Base
/// 为基准解析成 `<mountpoint>/track1`。没有这个头时，`/live` 会被
/// 当成文件路径，相对 track 反而落到根目录。
fn content_base(req: &RtspRequest) -> Option<String> {
    // Url 目前只有一个变体，直接解构即可。
    let Url::Path(raw) = &req.url;
    if raw.is_empty() || raw == "*" {
        return None;
    }

    let base = if raw.contains("://") {
        raw.to_string()
    } else {
        let host = header_value(req, "Host")?;
        if raw.starts_with('/') {
            format!("rtsp://{}{}", host, raw)
        } else {
            format!("rtsp://{}/{}", host, raw)
        }
    };

    // 去掉 query/fragment 和 userinfo，避免把凭据写进 SDP。
    let base = base.split(['?', '#']).next().unwrap_or_default();
    let base = strip_userinfo(base);

    if base.ends_with('/') {
        Some(base)
    } else {
        Some(format!("{}/", base))
    }
}

/// 去掉 `scheme://user:pass@host` 里的 userinfo。
fn strip_userinfo(url: &str) -> String {
    let scheme_end = match url.find("://") {
        Some(index) => index,
        None => return url.to_string(),
    };
    let auth_start = scheme_end + 3;
    let rest = &url[auth_start..];
    let authority_end = rest.find('/').unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) => format!("{}{}", &url[..auth_start], &rest[at + 1..]),
        None => url.to_string(),
    }
}

/// RTP-Info 的 url 必须与 SETUP 使用的 track URL 一致.
/// 客户端可能发绝对 URL, 也可能发相对路径(用 Host 头补全).
fn rtp_info_url(req: &RtspRequest, track_url: Option<&str>) -> String {
    let url = track_url
        .map(str::to_string)
        .or_else(|| match &req.url {
            Url::Path(url) if !url.is_empty() => Some(url.clone()),
            _ => None,
        })
        .unwrap_or_default();

    if url.contains("://") {
        return url;
    }
    match req.headers.get("Host") {
        Some(host) if !url.is_empty() => {
            format!("rtsp://{}/{}", host, url.trim_start_matches('/'))
        }
        Some(host) => format!("rtsp://{}/track1", host),
        None if !url.is_empty() => url,
        None => "track1".to_string(),
    }
}

impl<'a> Handler for PlayHandler<'a> {
    fn handle(&mut self, req: &RtspRequest) -> RtspResponse<'_> {
        let mut headers: LinkedHashMap<&str, String> = LinkedHashMap::new();

        headers.insert("CSeq", cseq(req));
        headers.insert("User-Agent", "rtsp-server".to_owned());

        let (rtp_info, session_id, timeout_secs) = {
            let session = self.session.lock().unwrap_or_else(|e| e.into_inner());
            (
                rtp_info_for(req, &session),
                session.session_id.clone(),
                session.timeout().as_secs(),
            )
        };
        headers.insert(
            "Session",
            format!("{};timeout={}", session_id, timeout_secs),
        );
        // 每个 SETUP 过的 track 都有一条 RTP-Info。每个客户端连接新建 sink,
        // 序列号和时间戳都从 0 开始。
        headers.insert("RTP-Info", rtp_info);
        headers.insert("Range", "npt=0.000-".to_string());
        headers.insert("Scale", "1.000".to_string());
        headers.insert("Cache-Control", "no-cache".to_string());

        RtspResponse::new("200", Some(headers), None)
    }
}

fn rtp_info_for(req: &RtspRequest, session: &Session<'_>) -> String {
    let mut entries = Vec::new();
    for track in [Track::Video, Track::Audio] {
        if let Some(url) = session.track_url(track) {
            entries.push(format!(
                "url={};seq=0;rtptime=0",
                rtp_info_url(req, Some(url))
            ));
        }
    }
    if entries.is_empty() {
        entries.push(format!("url={};seq=0;rtptime=0", rtp_info_url(req, None)));
    }
    entries.join(",")
}

impl<'a> Handler for TeardownHandler<'a> {
    fn handle(&mut self, req: &RtspRequest) -> RtspResponse<'_> {
        let mut headers: LinkedHashMap<&str, String> = LinkedHashMap::new();

        headers.insert("CSeq", cseq(req));
        headers.insert("User-Agent", "rtsp-server".to_owned());

        // check session.. to do list.
        //
        let session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        headers.insert(
            "Session",
            format!(
                "{};timeout={}",
                session.session_id,
                session.timeout().as_secs()
            ),
        );

        session.teardown();
        RtspResponse::new("200", Some(headers), None)
    }
}

impl<'a> Handler for PauseHandler<'a> {
    fn handle(&mut self, req: &RtspRequest) -> RtspResponse<'_> {
        let mut headers: LinkedHashMap<&str, String> = LinkedHashMap::new();

        let seq = header_value(req, "CSeq").unwrap_or("0");
        headers.insert("CSeq", seq.to_owned());
        headers.insert("User-Agent", USER_AGENT.to_string());

        let session = self.session.lock().unwrap_or_else(|e| e.into_inner());
        headers.insert(
            "Session",
            format!(
                "{};timeout={}",
                session.session_id,
                session.timeout().as_secs()
            ),
        );
        // 停发但保留 transport 和 sink，客户端可以再发 PLAY 继续。
        session.pause();

        RtspResponse::new("200", Some(headers), None)
    }
}

impl Handler for NotSupportedHandler {
    fn handle(&mut self, req: &RtspRequest) -> RtspResponse<'_> {
        let mut headers: LinkedHashMap<&str, String> = LinkedHashMap::new();
        headers.insert("CSeq", header_value(req, "CSeq").unwrap_or("0").to_owned());
        headers.insert("User-Agent", USER_AGENT.to_string());
        RtspResponse::new("501", Some(headers), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::{Method, Version};
    use std::collections::HashMap;

    fn req(url: &str, host: Option<&str>) -> RtspRequest {
        let mut headers = HashMap::new();
        if let Some(host) = host {
            headers.insert("Host".to_string(), host.to_string());
        }
        RtspRequest {
            method: Method::Play,
            version: Version::V1_0,
            url: Url::Path(url.to_string()),
            headers,
            msg_body: String::new(),
        }
    }

    #[test]
    fn content_base_keeps_absolute_mountpoint() {
        let r = req("rtsp://192.168.1.2:5544/live", None);
        assert_eq!(
            content_base(&r).as_deref(),
            Some("rtsp://192.168.1.2:5544/live/")
        );
    }

    #[test]
    fn content_base_resolves_relative_path_with_host() {
        let r = req("/live", Some("10.0.0.2:5544"));
        assert_eq!(
            content_base(&r).as_deref(),
            Some("rtsp://10.0.0.2:5544/live/")
        );
    }

    #[test]
    fn content_base_root_keeps_single_slash() {
        let r = req("/", Some("10.0.0.2:5544"));
        assert_eq!(content_base(&r).as_deref(), Some("rtsp://10.0.0.2:5544/"));
    }

    #[test]
    fn content_base_strips_userinfo_and_query() {
        let r = req("rtsp://admin:123456@10.0.0.2:5544/live?x=1", None);
        assert_eq!(
            content_base(&r).as_deref(),
            Some("rtsp://10.0.0.2:5544/live/")
        );
    }

    #[test]
    fn rtp_info_url_keeps_absolute_track_url() {
        let r = req("rtsp://192.168.1.2:5544/track1", None);
        assert_eq!(
            rtp_info_url(&r, Some("rtsp://192.168.1.2:5544/track1")),
            "rtsp://192.168.1.2:5544/track1"
        );
    }

    #[test]
    fn rtp_info_url_resolves_relative_url_with_host() {
        let r = req("/track1", Some("10.0.0.2:5544"));
        assert_eq!(
            rtp_info_url(&r, Some("/track1")),
            "rtsp://10.0.0.2:5544/track1"
        );
    }

    #[test]
    fn rtp_info_url_falls_back_to_track1() {
        let r = req("", Some("10.0.0.2:5544"));
        assert_eq!(rtp_info_url(&r, None), "rtsp://10.0.0.2:5544/track1");
    }
}

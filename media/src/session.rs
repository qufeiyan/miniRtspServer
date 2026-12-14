use std::{collections::HashMap, io, net::IpAddr, sync::Arc, time::Duration};
use tokio::{
    net::UdpSocket,
    sync::{watch, Mutex},
};

use crate::{
    audio::{open_audio_source, AudioCodec, AudioTrackInfo},
    codec::{
        parse,
        sps::{self, FrameRate},
    },
    ps,
    rtp::{
        rtp_audio::RtpSinkAudio,
        rtp_h264::RtpSinkH264,
        rtp_h265::RtpSinkH265,
        rtp_packet::{RtpSink, RtpStats},
    },
    sdp::{Fmtp, H264Fmtp, H265Fmtp, MediaInfo, RtpMap, SDP},
};

const RTP_PAYLOAD_TYPE_H26X: u8 = 96;
pub const VIDEO_SSRC: u32 = 12345678;
pub const AUDIO_SSRC: u32 = 12345679;

/// 一路媒体的 sink 句柄；tokio Mutex 允许发送任务在锁内 await 流式读取。
pub type SinkHandle = Arc<Mutex<Box<dyn RtpSink>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Track {
    Audio,
    Video,
    Uninitialized,
}

impl Track {
    pub fn as_str(self) -> &'static str {
        match self {
            Track::Audio => "audio",
            Track::Video => "video",
            Track::Uninitialized => "uninitialized",
        }
    }

    /// 从 SETUP 的 track URL 判断是视频还是音频。
    ///
    /// 只看路径最后一段，避免 mountpoint 里出现 `audio` 之类的词时误判：
    /// `track1`/`video` → 视频，`track2`/`audio` → 音频。
    /// 支持绝对 URL、相对路径以及带 query/fragment 的写法。
    pub fn from_url(url: &str) -> Option<Self> {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        // 去掉 scheme://authority，只保留路径。
        let path = match path.find("://") {
            Some(scheme_end) => {
                let rest = &path[scheme_end + 3..];
                match rest.find('/') {
                    Some(slash) => &rest[slash..],
                    None => "/",
                }
            }
            None => path,
        };

        let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        match last.to_ascii_lowercase().as_str() {
            "track1" | "video" => Some(Track::Video),
            "track2" | "audio" => Some(Track::Audio),
            _ => None,
        }
    }
}

impl From<&str> for Track {
    fn from(s: &str) -> Self {
        match s {
            "audio" => Track::Audio,
            "video" => Track::Video,
            _ => Track::Uninitialized,
        }
    }
}

impl From<Track> for String {
    fn from(track: Track) -> Self {
        track.as_str().to_string()
    }
}

/// 一路媒体在 SETUP 阶段协商出的传输方式。
#[derive(Debug, Clone)]
pub enum TrackTransport {
    Tcp {
        rtp_channel: u8,
        rtcp_channel: u8,
    },
    Udp {
        client_rtp_port: u16,
        client_rtcp_port: u16,
        server_rtp_port: u16,
        server_rtcp_port: u16,
        rtp_socket: Arc<UdpSocket>,
        rtcp_socket: Arc<UdpSocket>,
    },
}

impl TrackTransport {
    pub fn rtp_channel(&self) -> Option<u8> {
        match self {
            TrackTransport::Tcp { rtp_channel, .. } => Some(*rtp_channel),
            TrackTransport::Udp { .. } => None,
        }
    }

    /// TCP interleaved 的 RTCP channel；UDP 时为 None。
    pub fn rtcp_channel(&self) -> Option<u8> {
        match self {
            TrackTransport::Tcp { rtcp_channel, .. } => Some(*rtcp_channel),
            TrackTransport::Udp { .. } => None,
        }
    }

    /// UDP 模式下客户端接收 RTCP 的端口。
    pub fn client_rtcp_port(&self) -> Option<u16> {
        match self {
            TrackTransport::Udp {
                client_rtcp_port, ..
            } => Some(*client_rtcp_port),
            TrackTransport::Tcp { .. } => None,
        }
    }

    /// UDP 模式下服务端发送 RTCP 的 socket。
    pub fn rtcp_socket(&self) -> Option<Arc<UdpSocket>> {
        match self {
            TrackTransport::Udp { rtcp_socket, .. } => Some(Arc::clone(rtcp_socket)),
            TrackTransport::Tcp { .. } => None,
        }
    }

    /// SETUP 200 OK 里的 Transport 头。
    pub fn header(&self, ssrc: u32) -> String {
        match self {
            TrackTransport::Tcp {
                rtp_channel,
                rtcp_channel,
            } => format!(
                "RTP/AVP/TCP;unicast;interleaved={}-{};ssrc={}",
                rtp_channel, rtcp_channel, ssrc
            ),
            TrackTransport::Udp {
                client_rtp_port,
                client_rtcp_port,
                server_rtp_port,
                server_rtcp_port,
                ..
            } => format!(
                "RTP/AVP;unicast;client_port={}-{};server_port={}-{};ssrc={}",
                client_rtp_port, client_rtcp_port, server_rtp_port, server_rtcp_port, ssrc
            ),
        }
    }
}

/// PLAY / PAUSE / TEARDOWN 广播给所有发送任务的状态。
///
/// `closed` 和 `playing` 分开，是因为 PAUSE 之后还能再 PLAY，
/// 而 TEARDOWN 之后发送任务必须永久退出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayState {
    pub playing: bool,
    pub closed: bool,
}

impl PlayState {
    pub fn paused() -> Self {
        Self {
            playing: false,
            closed: false,
        }
    }

    pub fn playing() -> Self {
        Self {
            playing: true,
            closed: false,
        }
    }

    pub fn closed() -> Self {
        Self {
            playing: false,
            closed: true,
        }
    }
}

impl Default for PlayState {
    fn default() -> Self {
        PlayState::paused()
    }
}

/// 一条 track 的 RTCP 快照。
pub struct RtcpTrack {
    pub track: Track,
    pub ssrc: u32,
    pub clock_rate: u32,
    pub stats: RtpStats,
}

pub struct Session<'a> {
    /// 预留给未来的 SDP session 名，当前生成 SDP 时用固定值。
    #[allow(dead_code)]
    session_name: &'a str,
    pub session_id: String,
    /// 每路媒体的 RTP sink。key 是 track 名（video/audio）。
    pub sinks: HashMap<String, SinkHandle>,
    audio_info: Option<AudioTrackInfo>,
    fmtps: HashMap<String, Fmtp>,
    /// 从视频 SPS VUI 解析出的真实帧率；没有 VUI 时用 25fps。
    video_frame_rate: FrameRate,
    /// 视频码流文件路径。sink 用 `tokio::fs::File` 按需流式读取。
    video_file: Option<Arc<String>>,
    audio_file: Option<Arc<String>>,
    /// PS 容器探测结果；普通裸 H.264/H.265 文件为 `None`。
    ps_probe: Option<ps::Probe>,
    /// SETUP 时客户端请求的每个 track URL，PLAY 的 RTP-Info 要引用它们。
    track_urls: HashMap<String, String>,
    transports: HashMap<String, TrackTransport>,
    pub peer_ip: IpAddr,
    /// PLAY/PAUSE/TEARDOWN 状态，每个媒体发送任务订阅一份。
    tx_play: watch::Sender<PlayState>,
    /// 连接空闲多久后判定 session 超时（RTSP `Session: ...;timeout=`）。
    timeout: Duration,
}

impl<'a> Session<'a> {
    /// 构造一个连接的媒体会话。
    ///
    /// 视频/音频文件保持路径，播放时用 `tokio::fs::File` 流式读取；
    /// 参数集只扫描文件开头，不会把整个文件读进内存。任何文件/参数集
    /// 错误都以 `Err` 返回，由调用方决定如何响应，绝不在 accept 循环里 panic。
    pub async fn new(
        session_name: &'a str,
        video_file: Option<Arc<String>>,
        audio_file: Option<Arc<String>>,
        peer_ip: IpAddr,
        tx_play: watch::Sender<PlayState>,
        timeout: Duration,
    ) -> io::Result<Self> {
        const CHARSET: &[u8] = b"0123456789";
        const SESSION_LEN: usize = 10;
        use rand::Rng;
        let mut rng = rand::thread_rng();
        let session_id: String = (0..SESSION_LEN)
            .map(|_| {
                let idx = rng.gen_range(0..CHARSET.len());
                CHARSET[idx] as char
            })
            .collect();

        let mut session = Session {
            session_name,
            session_id,
            sinks: HashMap::new(),
            audio_info: None,
            fmtps: HashMap::new(),
            video_frame_rate: FrameRate::default(),
            video_file,
            audio_file,
            ps_probe: None,
            track_urls: HashMap::new(),
            transports: HashMap::new(),
            peer_ip,
            tx_play,
            timeout,
        };

        // PS 容器要先拆包找到参数集；普通裸流继续走原来的扫描逻辑。
        if let Some(path) = session.video_file.clone() {
            session.ps_probe = ps::probe_if_ps(path.as_str()).await?;
            if let Some(probe) = &session.ps_probe {
                log::debug!(
                    "PS container detected: video={:?}, audio={:?}",
                    probe.video.as_ref().map(|video| video.codec),
                    probe.audio.as_ref().map(|audio| audio.codec)
                );
            }
        }

        session.add_fmtp(Track::Video).await?;

        let clock_rate = 90000;
        let frame_rate = session.video_frame_rate;
        let path = session
            .video_file
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no video file"))?;
        match session.fmtps.get(&String::from(Track::Video)).unwrap() {
            Fmtp::H264(fmtp) => {
                let rtp_sink: Box<dyn RtpSink> = if session.ps_probe.is_some() {
                    let source = ps::PsVideoSource::open(path.as_str(), true).await?;
                    Box::new(RtpSinkH264::from_source(
                        Box::new(source),
                        fmtp.payload_type as u8,
                        clock_rate,
                        frame_rate,
                        VIDEO_SSRC,
                    ))
                } else {
                    Box::new(RtpSinkH264::new(
                        path,
                        fmtp.payload_type as u8,
                        clock_rate,
                        frame_rate,
                        VIDEO_SSRC,
                        true,
                    ))
                };
                session.add_sink(Track::Video, Arc::new(Mutex::new(rtp_sink)));
            }
            Fmtp::H265(fmtp) => {
                let rtp_sink: Box<dyn RtpSink> = if session.ps_probe.is_some() {
                    let source = ps::PsVideoSource::open(path.as_str(), true).await?;
                    Box::new(RtpSinkH265::from_source(
                        Box::new(source),
                        fmtp.payload_type as u8,
                        clock_rate,
                        frame_rate,
                        VIDEO_SSRC,
                    ))
                } else {
                    Box::new(RtpSinkH265::new(
                        path,
                        fmtp.payload_type as u8,
                        clock_rate,
                        frame_rate,
                        VIDEO_SSRC,
                        true,
                    ))
                };
                session.add_sink(Track::Video, Arc::new(Mutex::new(rtp_sink)));
            }
            Fmtp::Aac(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "video track is not H.264/H.265",
                ))
            }
        }

        // PS 文件里的音频默认随视频一起推；显式 --audio 则覆盖它。
        let embedded_audio = session
            .ps_probe
            .as_ref()
            .and_then(|probe| probe.audio.as_ref())
            .is_some();
        let audio_file = session.audio_file.clone().or_else(|| {
            if embedded_audio {
                session.video_file.clone()
            } else {
                None
            }
        });

        if let Some(audio_file) = audio_file {
            match open_audio_source(audio_file.as_ref(), true).await {
                Ok(source) => {
                    let info = source.info().clone();
                    log::debug!(
                        "audio track: {:?}, {} Hz, {} ch, payload={}",
                        info.codec,
                        info.clock_rate,
                        info.channels,
                        info.payload_type
                    );
                    let sink: Box<dyn RtpSink> = Box::new(RtpSinkAudio::new(source, AUDIO_SSRC));
                    session.audio_info = Some(info);
                    session.add_sink(Track::Audio, Arc::new(Mutex::new(sink)));
                }
                Err(error) => {
                    log::error!("open audio file {} failed: {}", audio_file, error);
                }
            }
        }

        Ok(session)
    }

    fn add_sink(&mut self, track: Track, sink: SinkHandle) {
        self.sinks.insert(String::from(track), sink);
    }

    pub fn sink(&self, track: Track) -> Option<SinkHandle> {
        self.sinks.get(track.as_str()).cloned()
    }

    /// 取所有已建立 sink 的句柄，供异步收集 RTCP 统计（tokio Mutex 不能在
    /// 持有 session 的 std 锁时 await）。
    pub fn sink_handles(&self) -> Vec<(Track, SinkHandle)> {
        [Track::Video, Track::Audio]
            .into_iter()
            .filter_map(|track| {
                let key = track.as_str();
                self.sinks.get(key).map(|sink| (track, Arc::clone(sink)))
            })
            .collect()
    }

    pub fn audio_info(&self) -> Option<&AudioTrackInfo> {
        self.audio_info.as_ref()
    }

    pub fn has_audio(&self) -> bool {
        self.audio_info.is_some()
    }

    async fn add_fmtp(&mut self, track: Track) -> io::Result<()> {
        if track != Track::Video {
            return Ok(());
        }

        // PS 容器：参数集已经在探测阶段从 PES payload 里拆出来了。
        if let Some(video) = self
            .ps_probe
            .as_ref()
            .and_then(|probe| probe.video.as_ref())
            .cloned()
        {
            let psm_fps = video.fps;
            match video.parameter_sets {
                parse::ParameterSet::H264 { sps, pps } => self.set_h264_fmtp(sps, pps, psm_fps),
                parse::ParameterSet::H265 { vps, sps, pps } => {
                    self.set_h265_fmtp(vps, sps, pps, psm_fps)
                }
                parse::ParameterSet::Other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "no H.264/H.265 parameter sets in PS file",
                    ))
                }
            }
            return Ok(());
        }

        let path = self
            .video_file
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no video file"))?;
        match parse::parse_parameter_sets(path.as_str()).await? {
            parse::ParameterSet::H264 { sps, pps } => self.set_h264_fmtp(sps, pps, None),
            parse::ParameterSet::H265 { vps, sps, pps } => self.set_h265_fmtp(vps, sps, pps, None),
            parse::ParameterSet::Other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "no H.264/H.265 parameter sets in video file",
                ));
            }
        }
        Ok(())
    }

    fn set_h264_fmtp(&mut self, sps: Vec<u8>, pps: Vec<u8>, fallback: Option<FrameRate>) {
        match sps::parse_h264_sps(&sps) {
            Some(info) => {
                if let Some(fps) = info.fps {
                    self.video_frame_rate = fps;
                } else if let Some(fps) = fallback {
                    self.video_frame_rate = fps;
                    log::debug!(
                        "PSM AVC timing-HRD (0x2A) gives {:.3} fps (H.264 SPS has no VUI)",
                        fps.fps()
                    );
                } else {
                    log::debug!(
                        "H.264 SPS has no VUI timing info, use {:.3} fps",
                        self.video_frame_rate.fps()
                    );
                }
                log::debug!(
                    "H.264 SPS: profile={}, level={}, fps={:.3}",
                    info.profile_idc,
                    info.level_idc,
                    self.video_frame_rate.fps()
                );
            }
            None => {
                if let Some(fps) = fallback {
                    self.video_frame_rate = fps;
                    log::debug!(
                        "PSM AVC timing-HRD (0x2A) gives {:.3} fps (parse H.264 SPS failed)",
                        fps.fps()
                    );
                }
                log::debug!("parse H.264 SPS failed");
            }
        }

        let profile_level_id = if sps.len() >= 4 {
            sps[1..4].to_vec()
        } else {
            Vec::new()
        };
        let h264_fmtp = H264Fmtp {
            payload_type: RTP_PAYLOAD_TYPE_H26X as u16,
            packetization_mode: 1,
            profile_level_id,
            sps,
            pps,
        };
        self.fmtps
            .insert(String::from(Track::Video), Fmtp::H264(h264_fmtp));
    }

    fn set_h265_fmtp(
        &mut self,
        vps: Vec<u8>,
        sps: Vec<u8>,
        pps: Vec<u8>,
        fallback: Option<FrameRate>,
    ) {
        let (profile_id, tier_flag, level_id) = match sps::parse_h265_sps(&sps) {
            Some(info) => {
                if let Some(fps) = info.fps {
                    self.video_frame_rate = fps;
                } else if let Some(fps) = fallback {
                    self.video_frame_rate = fps;
                    log::debug!(
                        "PSM AVC timing-HRD (0x2A) gives {:.3} fps (H.265 SPS has no VUI)",
                        fps.fps()
                    );
                } else {
                    log::debug!(
                        "H.265 SPS has no VUI timing info, use {:.3} fps",
                        self.video_frame_rate.fps()
                    );
                }
                log::debug!(
                    "H.265 SPS: profile={}, tier={}, level={}, fps={:.3}",
                    info.profile_idc,
                    info.tier_flag as u8,
                    info.level_idc,
                    self.video_frame_rate.fps()
                );
                (
                    Some(info.profile_idc),
                    Some(info.tier_flag),
                    Some(info.level_idc),
                )
            }
            None => {
                if let Some(fps) = fallback {
                    self.video_frame_rate = fps;
                    log::debug!(
                        "PSM AVC timing-HRD (0x2A) gives {:.3} fps (parse H.265 SPS failed)",
                        fps.fps()
                    );
                }
                log::debug!("parse H.265 SPS failed");
                (None, None, None)
            }
        };

        let h265_fmtp = H265Fmtp {
            payload_type: RTP_PAYLOAD_TYPE_H26X as u16,
            profile_id,
            tier_flag,
            level_id,
            vps,
            sps,
            pps,
        };
        self.fmtps
            .insert(String::from(Track::Video), Fmtp::H265(h265_fmtp));
    }

    pub fn generare_sdp(&self) -> SDP {
        let mut medias = Vec::new();

        if let Some(fmtp) = self.fmtps.get("video") {
            let encoding_name = match fmtp {
                Fmtp::H264(_) => "H264",
                Fmtp::H265(_) => "H265",
                Fmtp::Aac(_) => "MPEG4-GENERIC",
            };
            let rtpmap = RtpMap {
                payload_type: RTP_PAYLOAD_TYPE_H26X as u16,
                encoding_name: encoding_name.to_string(),
                clock_rate: 90000,
                encoding_param: String::new(),
            };

            let mut attribute = HashMap::new();
            attribute.insert("control".to_string(), "track1".to_string());
            // RTSP 用 SETUP 协商端口，SDP 里写 0 即可。
            let video_media_info = MediaInfo {
                media_type: "video".to_string(),
                port: 0,
                protocol: "RTP/AVP".to_string(),
                fmts: vec![RTP_PAYLOAD_TYPE_H26X],
                bandwidth: None,
                rtpmap,
                fmtp: Some(fmtp.clone()),
                attribute,
            };
            medias.push(video_media_info);
        }

        if let Some(info) = &self.audio_info {
            let rtpmap = RtpMap {
                payload_type: info.payload_type as u16,
                encoding_name: info.codec.encoding_name().to_string(),
                clock_rate: info.clock_rate,
                encoding_param: if info.codec == AudioCodec::Aac {
                    info.channels.to_string()
                } else {
                    String::new()
                },
            };

            let mut attribute = HashMap::new();
            attribute.insert("control".to_string(), "track2".to_string());
            let audio_media_info = MediaInfo {
                media_type: "audio".to_string(),
                port: 0,
                protocol: "RTP/AVP".to_string(),
                fmts: vec![info.payload_type],
                bandwidth: None,
                rtpmap,
                fmtp: info.fmtp.clone(),
                attribute,
            };
            medias.push(audio_media_info);
        }

        use std::time::{SystemTime, UNIX_EPOCH};
        let start = SystemTime::now();
        let since_the_epoch = start
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards");
        let session_id = since_the_epoch.as_secs();
        let session_id_str = session_id.to_string();
        let mut attribute = HashMap::new();
        attribute.insert("control".to_string(), "*".to_string());

        let address = "0.0.0.0";
        SDP::new(session_id_str, address.to_string(), medias, Some(attribute))
    }

    /// 记录 SETUP 使用的 track URL。PLAY 响应里的 RTP-Info 必须引用它,
    /// 否则客户端会按错误的 URL 匹配流。
    pub fn set_track_url(&mut self, track: Track, url: String) {
        self.track_urls.insert(String::from(track), url);
    }

    pub fn track_url(&self, track: Track) -> Option<&str> {
        self.track_urls.get(track.as_str()).map(String::as_str)
    }

    pub fn set_transport(&mut self, track: Track, transport: TrackTransport) {
        self.transports.insert(String::from(track), transport);
    }

    pub fn transport(&self, track: Track) -> Option<TrackTransport> {
        self.transports.get(track.as_str()).cloned()
    }

    pub fn ssrc(&self, track: Track) -> u32 {
        match track {
            Track::Audio => AUDIO_SSRC,
            _ => VIDEO_SSRC,
        }
    }

    pub fn play(&self) {
        let _ = self.tx_play.send_replace(PlayState::playing());
    }

    /// PAUSE：停发但保留 sink 和 transport，之后可以再 PLAY。
    pub fn pause(&self) {
        let _ = self.tx_play.send_replace(PlayState::paused());
    }

    pub fn teardown(&self) {
        let _ = self.tx_play.send_replace(PlayState::closed());
    }

    pub fn play_state(&self) -> PlayState {
        *self.tx_play.borrow()
    }

    /// 会话空闲超时时间（`Session: ...;timeout=` 的秒数来源）。
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn subscribe(&self) -> watch::Receiver<PlayState> {
        self.tx_play.subscribe()
    }

    /// 生成 RTCP 所需的每 track 统计快照（测试用）。
    #[cfg(test)]
    pub async fn rtcp_tracks(&self) -> Vec<RtcpTrack> {
        collect_rtcp_tracks(self.sink_handles()).await
    }
}

/// 逐个锁住 sink 收集 RTCP 快照。
pub async fn collect_rtcp_tracks(sinks: Vec<(Track, SinkHandle)>) -> Vec<RtcpTrack> {
    let mut tracks = Vec::new();
    for (track, sink) in sinks {
        let sink = sink.lock().await;
        tracks.push(RtcpTrack {
            track,
            ssrc: sink.ssrc(),
            clock_rate: sink.clock_rate(),
            stats: sink.stats(),
        });
    }
    tracks
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个不依赖媒体文件的 Session，用于验证 PLAY/PAUSE 状态机。
    fn session() -> (Session<'static>, watch::Receiver<PlayState>) {
        let (tx_play, rx) = watch::channel(PlayState::default());
        let session = Session {
            session_name: "test",
            session_id: "1234567890".to_string(),
            sinks: HashMap::new(),
            audio_info: None,
            fmtps: HashMap::new(),
            video_frame_rate: FrameRate::default(),
            video_file: None,
            audio_file: None,
            ps_probe: None,
            track_urls: HashMap::new(),
            transports: HashMap::new(),
            peer_ip: "127.0.0.1".parse().unwrap(),
            tx_play,
            timeout: Duration::from_secs(60),
        };
        (session, rx)
    }

    #[test]
    fn pause_keeps_stream_reusable_and_teardown_closes_it() {
        let (session, mut rx) = session();

        assert!(!session.play_state().playing);

        session.play();
        assert_eq!(*rx.borrow_and_update(), PlayState::playing());

        session.pause();
        let paused = *rx.borrow_and_update();
        assert!(!paused.playing);
        assert!(!paused.closed);

        // PAUSE 之后还能再 PLAY
        session.play();
        assert!(*rx.borrow_and_update() == PlayState::playing());

        session.teardown();
        let closed = *rx.borrow_and_update();
        assert!(closed.closed);
        assert!(!closed.playing);
    }

    #[tokio::test]
    async fn empty_session_has_no_rtcp_tracks() {
        let (session, _rx) = session();
        assert!(session.rtcp_tracks().await.is_empty());
    }

    #[test]
    fn track_from_url_matches_last_segment_only() {
        assert_eq!(Track::from_url("track1"), Some(Track::Video));
        assert_eq!(Track::from_url("/live/track1"), Some(Track::Video));
        assert_eq!(Track::from_url("/live/video"), Some(Track::Video));
        assert_eq!(
            Track::from_url("rtsp://host:5544/live/track2?x=1"),
            Some(Track::Audio)
        );
        assert_eq!(Track::from_url("/live/audio/"), Some(Track::Audio));
        // mountpoint 里出现 audio 不再误判
        assert_eq!(Track::from_url("/audiofile/track1"), Some(Track::Video));
        assert_eq!(Track::from_url("/audiofile"), None);
        assert_eq!(Track::from_url("/live"), None);
        assert_eq!(Track::from_url(""), None);
    }
}

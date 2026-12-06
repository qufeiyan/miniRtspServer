use media::rtp::rtcp::{self, SenderReport};
use media::rtp::rtp_packet::{InterleavedOutput, PacketBuffer, RtpOutput};
use media::session::{PlayState, Session, Track, TrackTransport};
use rtsp::{connection::Connection, request::RtspRequest, router::Router};

use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt},
    net::{
        tcp::OwnedWriteHalf,
        TcpListener,
    },
    sync::{watch, Mutex as AsyncMutex},
};

/// RTCP Sender Report 的发送间隔。
const RTCP_INTERVAL: Duration = Duration::from_secs(5);

/// 音视频两条流共用同一个 CNAME，接收端据此判定它们属于同一端点。
const RTCP_CNAME: &str = "miniRtspServer";

pub struct Server<'a> {
    socket_addr: &'a str,
    video_file: Arc<String>,
    audio_file: Option<Arc<String>>,
}

impl<'a> Server<'a> {
    pub fn new(
        socket_addr: &'a str,
        video_file: Arc<String>,
        audio_file: Option<Arc<String>>,
    ) -> Self {
        Server {
            socket_addr,
            video_file,
            audio_file,
        }
    }

    async fn handle_client(mut connection: Connection<'_>) {
        loop {
            let mut rtsp_request: Vec<String> = Vec::new();
            loop {
                let mut line = String::new();
                match connection.reader().read_line(&mut line).await {
                    Ok(0) => {
                        log::info!("client closed connection");
                        return;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        log::error!("read request failed: {}", e);
                        return;
                    }
                }
                if line.trim().is_empty() {
                    break;
                }
                rtsp_request.push(line);
            }

            if rtsp_request.is_empty() {
                continue;
            }
            let req: RtspRequest = rtsp_request.join("\r\n").into();
            log::info!("req: {:#?}", rtsp_request);
            Router::route(req, &connection).await;
        }
    }

    pub async fn run(&self) {
        let listener = TcpListener::bind(self.socket_addr).await.unwrap();
        loop {
            let (stream, addr) = match listener.accept().await {
                Ok(conn) => conn,
                Err(e) => {
                    log::error!("accept failed: {}", e);
                    continue;
                }
            };
            log::info!("accept a new connection from {}", addr);

            // 同一条 TCP 连接: 读端给请求处理, 写端由 RTSP 响应与 RTP 数据共享
            let (read_half, write_half) = stream.into_split();
            let writer = Arc::new(AsyncMutex::new(write_half));
            let (tx_play, _rx) = watch::channel(PlayState::default());

            let session = Arc::new(Mutex::new(Session::new(
                "session",
                Some(Arc::clone(&self.video_file)),
                self.audio_file.clone(),
                addr.ip(),
                tx_play,
            )));
            let has_audio = session.lock().unwrap().has_audio();

            // RTSP 请求处理任务
            let session_clone = Arc::clone(&session);
            let writer_clone = Arc::clone(&writer);
            tokio::spawn(async move {
                let connection = Connection::new(read_half, writer_clone, session_clone);
                Server::handle_client(connection).await;
            });

            // 视频 RTP 推流任务
            let session_clone = Arc::clone(&session);
            let writer_clone = Arc::clone(&writer);
            tokio::spawn(async move {
                Server::run_track(session_clone, writer_clone, Track::Video).await;
            });

            // 音频 RTP 推流任务
            if has_audio {
                let session_clone = Arc::clone(&session);
                let writer_clone = Arc::clone(&writer);
                tokio::spawn(async move {
                    Server::run_track(session_clone, writer_clone, Track::Audio).await;
                });
            }

            // RTCP SR/SDES 发送任务
            let session_clone = Arc::clone(&session);
            let writer_clone = Arc::clone(&writer);
            tokio::spawn(async move {
                Server::run_rtcp(session_clone, writer_clone).await;
            });
        }
    }

    /// 视频/音频共用的发送循环。
    ///
    /// sink 自己持有媒体源，这里只负责按 `frame_duration()` 节流、
    /// 处理 PLAY/PAUSE/TEARDOWN 状态，并把裸 RTP 包按传输方式发出去。
    async fn run_track(
        session: Arc<Mutex<Session<'static>>>,
        writer: Arc<AsyncMutex<OwnedWriteHalf>>,
        track: Track,
    ) {
        let mut play_rx = match session.lock() {
            Ok(session) => session.subscribe(),
            Err(_) => return,
        };
        if !wait_for_play(&mut play_rx).await {
            return;
        }

        let (sink, transport, peer_ip, frame_duration) = {
            let session = match session.lock() {
                Ok(session) => session,
                Err(_) => return,
            };
            let sink = match session.sink(track) {
                Some(sink) => sink,
                None => return,
            };
            let transport = match session.transport(track) {
                Some(transport) => transport,
                None => return,
            };
            let frame_duration = match sink.lock() {
                Ok(sink) => sink.frame_duration(),
                Err(_) => return,
            };
            (sink, transport, session.peer_ip, frame_duration)
        };

        // ticker 必须是「绝对网格」节拍器，不能用 MissedTickBehavior::Delay：
        // Delay 在每次迟到时把下一个 deadline 重锚为 now + period，等于把每帧
        // 的发送开销（锁竞争、write_all、runtime 调度）永久加进周期，实际周期
        // 变成 period + overhead。RTP 时间戳仍按帧精确 +samples，于是媒体时钟
        // 速率 = period / (period + overhead) < 1，随时间线性慢于墙钟；播放端
        // 音频队列（ffplay 以音频为 master）被逐步抽干后欠载，表现为「放几圈后
        // 没声」，且永不恢复。
        //
        // Burst 保持 deadline += period，迟到时立即补 tick，平均速率精确等于
        // 1 / period，媒体时钟与墙钟同步；代价是客户端长时间背压后恢复时会突发
        // 补发一串包，但时间戳连续、不丢帧。Skip 虽也不累积漂移，但迟到超过一个
        // 周期时会直接丢帧，媒体时间轴永久少一截，同样会重新引入这种落后。
        let mut ticker = tokio::time::interval(frame_duration);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);

        loop {
            ticker.reset();
            loop {
                tokio::select! {
                    _ = ticker.tick() => {}
                    changed = play_rx.changed() => {
                        let state = *play_rx.borrow();
                        if changed.is_err() || state.closed {
                            return;
                        }
                        // PAUSE: 不消费下一帧，恢复后从同一位置继续
                        if !state.playing {
                            break;
                        }
                        continue;
                    }
                }

                let mut buf = PacketBuffer::new();
                let has_frame = match sink.lock() {
                    Ok(mut sink) => sink.handle_next(&mut buf),
                    Err(_) => return,
                };
                if !has_frame {
                    log::warn!("{:?} source ended, stop sending RTP", track);
                    return;
                }
                if !buf.is_empty() {
                    if let Err(error) = send_rtp(&buf, &transport, &writer, peer_ip).await {
                        log::info!("write {:?} RTP failed: {}, stop play", track, error);
                        return;
                    }
                }
            }

            if !wait_for_play(&mut play_rx).await {
                return;
            }
        }
    }

    /// 每 5 秒给每个已 SETUP 的 track 发 SR + SDES；TEARDOWN 时发 BYE。
    async fn run_rtcp(
        session: Arc<Mutex<Session<'static>>>,
        writer: Arc<AsyncMutex<OwnedWriteHalf>>,
    ) {
        let mut play_rx = match session.lock() {
            Ok(session) => session.subscribe(),
            Err(_) => return,
        };
        let mut ticker = tokio::time::interval(RTCP_INTERVAL);
        // 同 run_track：用绝对网格，避免 Delay 把发送开销累进周期，让 SR 间隔
        // 越拉越长（SR 迟到本身不致命，但间隔单调变大说明已偏离实时）。
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
        let peer_ip = match session.lock() {
            Ok(session) => session.peer_ip,
            Err(_) => return,
        };

        loop {
            if !wait_for_play(&mut play_rx).await {
                return;
            }
            ticker.reset();

            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        send_sender_reports(&session, &writer, peer_ip).await;
                    }
                    changed = play_rx.changed() => {
                        let state = *play_rx.borrow();
                        if changed.is_err() || state.closed {
                            send_bye(&session, &writer, peer_ip).await;
                            return;
                        }
                        if !state.playing {
                            break;
                        }
                    }
                }
            }
        }
    }
}

/// 等到状态为 playing；TEARDOWN 或 channel 关闭时返回 false。
async fn wait_for_play(rx: &mut watch::Receiver<PlayState>) -> bool {
    loop {
        let state = *rx.borrow();
        if state.closed {
            return false;
        }
        if state.playing {
            return true;
        }
        if rx.changed().await.is_err() {
            return false;
        }
    }
}

async fn send_sender_reports(
    session: &Arc<Mutex<Session<'static>>>,
    writer: &Arc<AsyncMutex<OwnedWriteHalf>>,
    peer_ip: IpAddr,
) {
    let tracks = match session.lock() {
        Ok(session) => session.rtcp_tracks(),
        Err(_) => return,
    };
    let now = Instant::now();
    let (ntp_sec, ntp_frac) = rtcp::ntp_timestamp(SystemTime::now());

    for track in tracks {
        let report = SenderReport {
            ssrc: track.ssrc,
            ntp_sec,
            ntp_frac,
            // 把“最近一次发包”外推到 now，使 NTP 与 RTP 对应同一时刻。
            rtp_timestamp: track.stats.rtp_at(track.clock_rate, now),
            packet_count: track.stats.packets,
            octet_count: track.stats.octets,
        };
        let compound = rtcp::compound_sr(&report, RTCP_CNAME);

        let transport = match session.lock() {
            Ok(session) => session.transport(track.track),
            Err(_) => None,
        };
        if let Some(transport) = transport {
            if let Err(error) = send_rtcp(&compound, &transport, writer, peer_ip).await {
                log::debug!("send RTCP SR for {:?} failed: {}", track.track, error);
            }
        }
    }
}

async fn send_bye(
    session: &Arc<Mutex<Session<'static>>>,
    writer: &Arc<AsyncMutex<OwnedWriteHalf>>,
    peer_ip: IpAddr,
) {
    let tracks = match session.lock() {
        Ok(session) => session.rtcp_tracks(),
        Err(_) => return,
    };

    for track in tracks {
        let packet = rtcp::bye(&[track.ssrc]);
        let transport = match session.lock() {
            Ok(session) => session.transport(track.track),
            Err(_) => None,
        };
        if let Some(transport) = transport {
            let _ = send_rtcp(&packet, &transport, writer, peer_ip).await;
        }
    }
}

/// TCP 走 interleaved 的 RTCP channel，UDP 走 rtcp_socket。
async fn send_rtcp(
    packet: &[u8],
    transport: &TrackTransport,
    writer: &Arc<AsyncMutex<OwnedWriteHalf>>,
    peer_ip: IpAddr,
) -> std::io::Result<()> {
    match transport {
        TrackTransport::Tcp { .. } => {
            if let Some(channel) = transport.rtcp_channel() {
                let framed = rtcp::interleaved(channel, packet);
                writer.lock().await.write_all(&framed).await?;
            }
            Ok(())
        }
        TrackTransport::Udp { .. } => {
            if let (Some(socket), Some(port)) =
                (transport.rtcp_socket(), transport.client_rtcp_port())
            {
                socket.send_to(packet, SocketAddr::new(peer_ip, port))?;
            }
            Ok(())
        }
    }
}

/// 按传输方式发送裸 RTP 包：
/// TCP 加 `$` interleaved 头后一次写入；UDP 逐包 `send_to`。
async fn send_rtp(
    packets: &PacketBuffer,
    transport: &TrackTransport,
    writer: &Arc<AsyncMutex<OwnedWriteHalf>>,
    peer_ip: IpAddr,
) -> std::io::Result<()> {
    match transport {
        TrackTransport::Tcp { .. } => {
            let channel = match transport.rtp_channel() {
                Some(channel) => channel,
                None => return Ok(()),
            };
            // TCP 需要 interleaved 帧，仍然只在这里拼一次。
            let mut buf = Vec::new();
            {
                let mut out = InterleavedOutput::new(channel, &mut buf);
                for packet in packets.packets() {
                    out.write_packet(packet)?;
                }
            }
            writer.lock().await.write_all(&buf).await
        }
        TrackTransport::Udp {
            rtp_socket,
            client_rtp_port,
            ..
        } => {
            let peer = SocketAddr::new(peer_ip, *client_rtp_port);
            for packet in packets.packets() {
                rtp_socket.send_to(packet, peer)?;
            }
            Ok(())
        }
    }
}

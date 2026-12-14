use media::rtp::rtcp::{self, SenderReport};
use media::rtp::rtp_packet::{InterleavedOutput, PacketBuffer, RtpOutput, RTP_MAX_PACKET_SIZE};
use media::session::{collect_rtcp_tracks, PlayState, Session, Track, TrackTransport};
use rtsp::{
    auth::AuthConfig,
    connection::{try_read_interleaved, Connection, WriterHandle},
    request::RtspRequest,
    router::Router,
};

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::{io::AsyncBufReadExt, net::TcpListener, sync::watch};

/// RTCP Sender Report 的发送间隔。
const RTCP_INTERVAL: Duration = Duration::from_secs(5);

/// 音视频两条流共用同一个 CNAME，接收端据此判定它们属于同一端点。
const RTCP_CNAME: &str = "miniRtspServer";

/// 服务器启动配置。所有原先写死在代码里的值都从这里注入。
pub struct ServerConfig {
    pub socket_addr: String,
    pub video_file: Arc<String>,
    pub audio_file: Option<Arc<String>>,
    pub auth: Arc<AuthConfig>,
    pub session_timeout: Duration,
}

pub struct Server {
    config: ServerConfig,
    /// 正在服务的 session，进程收到退出信号时统一 teardown（触发 BYE）。
    sessions: Arc<Mutex<HashMap<u64, watch::Sender<PlayState>>>>,
    next_session_id: AtomicU64,
}

/// `Mutex` 中毒时取出内部值继续用，避免一个任务 panic 后级联 panic。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl Server {
    pub fn new(config: ServerConfig) -> Self {
        Server {
            config,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            next_session_id: AtomicU64::new(0),
        }
    }

    async fn handle_client(mut connection: Connection<'_>) {
        let timeout = lock(&connection.session).timeout();
        loop {
            // 播放中客户端只收 RTP/RTCP，不会发 RTSP 请求，此时不能按空闲超时
            // 断开，否则正常播放满一个 timeout 就会被服务端踢掉。只有暂停/未
            // 播放（客户端应周期性发请求保活）时才计时。
            let playing = lock(&connection.session).play_state().playing;
            let request = if playing {
                Some(read_request(&mut connection).await)
            } else {
                // 空闲超时时得到 None：结束会话，触发发送任务退出并由 RTCP 发 BYE。
                tokio::time::timeout(timeout, read_request(&mut connection))
                    .await
                    .ok()
            };

            let rtsp_request = match request {
                None => {
                    log::debug!("session idle for {:?}, closing connection", timeout);
                    return;
                }
                Some(Ok(Some(lines))) => lines,
                Some(Ok(None)) => {
                    log::debug!("client closed connection");
                    return;
                }
                Some(Err(error)) => {
                    log::error!("read request failed: {}", error);
                    return;
                }
            };

            if rtsp_request.is_empty() {
                continue;
            }
            let req: RtspRequest = rtsp_request.join("\r\n").into();
            log_request(&rtsp_request);
            Router::route(req, &connection).await;
        }
    }

    pub async fn run(&self, shutdown: impl std::future::Future<Output = ()>) {
        let listener = match TcpListener::bind(&self.config.socket_addr).await {
            Ok(listener) => listener,
            Err(error) => {
                log::error!("bind {} failed: {}", self.config.socket_addr, error);
                return;
            }
        };
        tokio::pin!(shutdown);

        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    let sessions = lock(&self.sessions);
                    log::debug!("shutdown signal received, closing {} session(s)", sessions.len());
                    for tx in sessions.values() {
                        let _ = tx.send_replace(PlayState::closed());
                    }
                    break;
                }
                accepted = listener.accept() => {
                    let (stream, addr) = match accepted {
                        Ok(conn) => conn,
                        Err(error) => {
                            log::error!("accept failed: {}", error);
                            continue;
                        }
                    };
                    log::debug!("accept a new connection from {}", addr);

                    let (read_half, write_half) = stream.into_split();
                    let writer = WriterHandle::spawn(write_half);
                    let (tx_play, _rx) = watch::channel(PlayState::default());

                    let session = match Session::new(
                        "session",
                        Some(Arc::clone(&self.config.video_file)),
                        self.config.audio_file.clone(),
                        addr.ip(),
                        tx_play.clone(),
                        self.config.session_timeout,
                    )
                    .await
                    {
                        Ok(session) => Arc::new(Mutex::new(session)),
                        Err(error) => {
                            log::error!("create session for {} failed: {}", addr, error);
                            continue;
                        }
                    };
                    let has_audio = lock(&session).has_audio();

                    let id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
                    lock(&self.sessions).insert(id, tx_play);

                    // RTSP 请求处理任务
                    let session_clone = Arc::clone(&session);
                    let writer_clone = writer.clone();
                    let auth = Arc::clone(&self.config.auth);
                    let sessions = Arc::clone(&self.sessions);
                    tokio::spawn(async move {
                        let connection =
                            Connection::new(read_half, writer_clone, Arc::clone(&session_clone), auth);
                        Server::handle_client(connection).await;
                        // 连接结束（客户端断开/超时）后停掉发送任务并清理注册表。
                        lock(&session_clone).teardown();
                        lock(&sessions).remove(&id);
                    });

                    // 视频 RTP 推流任务
                    let track_session = Arc::clone(&session);
                    let track_writer = writer.clone();
                    tokio::spawn(async move {
                        Server::run_track(track_session, track_writer, Track::Video).await;
                    });

                    // 音频 RTP 推流任务
                    if has_audio {
                        let track_session = Arc::clone(&session);
                        let track_writer = writer.clone();
                        tokio::spawn(async move {
                            Server::run_track(track_session, track_writer, Track::Audio).await;
                        });
                    }

                    // RTCP SR/SDES 发送任务
                    let track_session = Arc::clone(&session);
                    let track_writer = writer;
                    tokio::spawn(async move {
                        Server::run_rtcp(track_session, track_writer).await;
                    });
                }
            }
        }

        // 已通知所有推流任务 closed，给 RTCP 任务一点时间把 BYE 写出去。
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    /// 视频/音频共用的发送循环。
    ///
    /// sink 自己持有媒体源（流式文件读取），这里只负责按 `frame_duration()`
    /// 节流、处理 PLAY/PAUSE/TEARDOWN 状态，并把裸 RTP 包按传输方式发出去。
    async fn run_track(session: Arc<Mutex<Session<'static>>>, writer: WriterHandle, track: Track) {
        let mut play_rx = lock(&session).subscribe();
        if !wait_for_play(&mut play_rx).await {
            return;
        }

        // 先在 session 的 std 锁内取句柄，释放后再 await sink 的 tokio 锁。
        let (sink, transport, peer_ip) = {
            let session = lock(&session);
            let sink = match session.sink(track) {
                Some(sink) => sink,
                None => return,
            };
            let transport = match session.transport(track) {
                Some(transport) => transport,
                None => return,
            };
            (sink, transport, session.peer_ip)
        };
        let frame_duration = sink.lock().await.frame_duration();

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
                            log::debug!("{:?} paused, stop sending RTP", track);
                            break;
                        }
                        continue;
                    }
                }

                let mut buf = PacketBuffer::new();
                let has_frame = sink.lock().await.handle_next(&mut buf).await;
                if !has_frame {
                    log::debug!("{:?} source ended, stop sending RTP", track);
                    return;
                }
                if !buf.is_empty() {
                    if let Err(error) = send_rtp(&buf, &transport, &writer, peer_ip).await {
                        log::debug!("write {:?} RTP failed: {}, stop play", track, error);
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
    async fn run_rtcp(session: Arc<Mutex<Session<'static>>>, writer: WriterHandle) {
        let mut play_rx = lock(&session).subscribe();
        let peer_ip = lock(&session).peer_ip;
        let mut ticker = tokio::time::interval(RTCP_INTERVAL);
        // 同 run_track：用绝对网格，避免 Delay 把发送开销累进周期，让 SR 间隔
        // 越拉越长（SR 迟到本身不致命，但间隔单调变大说明已偏离实时）。
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);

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

/// 读一个完整的 RTSP 请求（到空行为止）。
///
/// 返回 `Ok(None)` 表示连接在帧边界处正常关闭。
///
/// TCP interleaved 模式下客户端会在请求之间插播 `$` 帧（通常是 RTCP RR）。
/// 这些帧是二进制，若交给 `read_line` 会被当成文本，轻则污染请求，重则因
/// 非法 UTF-8 直接断开连接；所以先摘掉它们再解析请求。
async fn read_request(connection: &mut Connection<'_>) -> io::Result<Option<Vec<String>>> {
    let mut lines = Vec::new();
    loop {
        if let Some((channel, payload)) = try_read_interleaved(connection.reader()).await? {
            log::debug!(
                "ignored inbound interleaved frame: channel={}, {} bytes",
                channel,
                payload.len()
            );
            continue;
        }

        let mut line = String::new();
        match connection.reader().read_line(&mut line).await {
            Ok(0) => {
                return Ok(if lines.is_empty() { None } else { Some(lines) });
            }
            Ok(_) => {}
            Err(error) => return Err(error),
        }
        if line.trim().is_empty() {
            break;
        }
        lines.push(line);
    }
    Ok(Some(lines))
}

/// RTSP 协议请求日志：默认唯一保留的 info 内容。
/// 输出完整请求行（方法 + URL + RTSP 版本），即客户端发送的第一行；
/// 完整头降到 debug 并脱敏 `Authorization`，仅在 `--verbose` 时输出。
fn log_request(raw: &[String]) {
    // raw 的第一行就是完整请求行，原样打印并去掉行尾换行。
    if let Some(line) = raw.first() {
        log::info!("{}", line.trim_end());
    }

    if log::log_enabled!(log::Level::Debug) {
        let redacted: Vec<String> = raw
            .iter()
            .map(|line| {
                if line
                    .trim_start()
                    .to_ascii_lowercase()
                    .starts_with("authorization:")
                {
                    "Authorization: <redacted>".to_string()
                } else {
                    line.trim_end().to_string()
                }
            })
            .collect();
        log::debug!("request: {:?}", redacted);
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
    writer: &WriterHandle,
    peer_ip: IpAddr,
) {
    let sinks = lock(session).sink_handles();
    let tracks = collect_rtcp_tracks(sinks).await;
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

        let transport = lock(session).transport(track.track);
        if let Some(transport) = transport {
            if let Err(error) = send_rtcp(&compound, &transport, writer, peer_ip).await {
                log::debug!("send RTCP SR for {:?} failed: {}", track.track, error);
            }
        }
    }
}

async fn send_bye(session: &Arc<Mutex<Session<'static>>>, writer: &WriterHandle, peer_ip: IpAddr) {
    let sinks = lock(session).sink_handles();
    let tracks = collect_rtcp_tracks(sinks).await;

    for track in tracks {
        let packet = rtcp::bye(&[track.ssrc]);
        let transport = lock(session).transport(track.track);
        if let Some(transport) = transport {
            let _ = send_rtcp(&packet, &transport, writer, peer_ip).await;
        }
    }
}

/// TCP 走 interleaved 的 RTCP channel，UDP 走 rtcp_socket。
async fn send_rtcp(
    packet: &[u8],
    transport: &TrackTransport,
    writer: &WriterHandle,
    peer_ip: IpAddr,
) -> io::Result<()> {
    match transport {
        TrackTransport::Tcp { .. } => {
            if let Some(channel) = transport.rtcp_channel() {
                let framed = rtcp::interleaved(channel, packet);
                writer.send(framed).await?;
            }
            Ok(())
        }
        TrackTransport::Udp { .. } => {
            if let (Some(socket), Some(port)) =
                (transport.rtcp_socket(), transport.client_rtcp_port())
            {
                socket
                    .send_to(packet, SocketAddr::new(peer_ip, port))
                    .await?;
            }
            Ok(())
        }
    }
}

/// 按传输方式发送裸 RTP 包：
/// TCP 加 `$` interleaved 头后一次写入；UDP 逐包 async `send_to`。
async fn send_rtp(
    packets: &PacketBuffer,
    transport: &TrackTransport,
    writer: &WriterHandle,
    peer_ip: IpAddr,
) -> io::Result<()> {
    match transport {
        TrackTransport::Tcp { .. } => {
            let channel = match transport.rtp_channel() {
                Some(channel) => channel,
                None => return Ok(()),
            };
            // 每个 RTP 包单独投递，绝不把整个 AU 塞进一条消息：
            // writer 队列按消息数限容（256），若一条消息是一个关键帧，
            // 积压量会随 AU 大小放大到几十甚至几百 MB。
            for packet in packets.packets() {
                // 包大小由打包器保证；这里再兜底一次，确保写队列内存上界成立。
                if packet.len() > RTP_MAX_PACKET_SIZE {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "RTP packet {} exceeds {RTP_MAX_PACKET_SIZE} bytes",
                            packet.len()
                        ),
                    ));
                }
                let mut buf = Vec::with_capacity(packet.len() + 4);
                {
                    let mut out = InterleavedOutput::new(channel, &mut buf);
                    out.write_packet(packet)?;
                }
                writer.send(buf).await?;
            }
            Ok(())
        }
        TrackTransport::Udp {
            rtp_socket,
            client_rtp_port,
            ..
        } => {
            let peer = SocketAddr::new(peer_ip, *client_rtp_port);
            for packet in packets.packets() {
                rtp_socket.send_to(packet, peer).await?;
            }
            Ok(())
        }
    }
}

# miniRtspServer 代码架构与实现解析

本文按当前工作区的实际代码编写，目标是回答三个问题：

1. 一个 RTSP 请求进来后，代码是怎么走的；
2. 一个 H.264/H.265 帧、一个音频帧是怎么变成 RTP 包的；
3. 音视频时间戳、TCP/UDP 传输、SDP 之间是什么关系。

> 说明：当前 crate 是二进制程序，不是 lib，因此不存在
> `miniRtspServer::start_server()` 这类库 API；README 的“集成到其他项目”也按这一
> 前提说明。本文描述的是“代码实际行为”，不是规划。

## 目录

1. [一分钟概览](#1-一分钟概览)
2. [快速运行](#2-快速运行)
3. [三个 crate 的分工](#3-三个-crate-的分工)
4. [总体运行时架构](#4-总体运行时架构)
5. [连接生命周期与 RTSP 交互](#5-连接生命周期与-rtsp-交互)
6. [Session：连接内的共享状态](#6-session连接内的共享状态)
7. [RTSP 协议层](#7-rtsp-协议层)
8. [视频链路：文件 → AU → RTP](#8-视频链路文件--au--rtp)
9. [音频链路：文件 → 编码帧 → RTP](#9-音频链路文件--编码帧--rtp)
10. [SDP 生成](#10-sdp-生成)
11. [TCP / UDP 发送路径](#11-tcp--udp-发送路径)
12. [时间戳与音视频同步](#12-时间戳与音视频同步)
13. [测试与端到端验证](#13-测试与端到端验证)
14. [已知限制与改进优先级](#14-已知限制与改进优先级)
15. [建议的阅读顺序](#15-建议的阅读顺序)
16. [关键数据结构速查](#16-关键数据结构速查)
17. [协议参考](#17-协议参考)
18. [一句话总结](#18-一句话总结)

---

## 1. 一分钟概览

这个服务器做的是：

```text
本地 H.264/H.265 Annex-B 文件
        +
本地音频文件（WAV / PCM / G.711 / ADTS AAC）
        +
MPEG-PS 文件（H.264/H.265 + G.711/AAC）
        │
        ▼
按帧读取 → 按 RTP 打包 → 通过 RTSP 协商出的通道发送
        │
        ├─ RTP/AVP/TCP：RTSP 同一条 TCP 连接上的 interleaved `$` 帧
        └─ RTP/AVP/UDP：每个 track 一对 UDP 端口
```

当前支持：

| 能力 | 实现 |
|---|---|
| 视频编码 | H.264、H.265 |
| 音频编码 | G.711 A-law（PCMA）、G.711 µ-law（PCMU）、AAC（ADTS / AAC-hbr） |
| 容器 | 裸 Annex-B / ADTS / WAV / PCM，MPEG-PS（PSM 识别音视频编码） |
| 传输 | RTP/AVP/TCP（interleaved）、RTP/AVP/UDP（unicast） |
| 认证 | Basic、Digest MD5 |
| 媒体源 | 文件，循环播放 |
| 音视频同步 | RTP-Info 起点对齐 + 每 5s RTCP SR/SDES（TCP interleaved / UDP） |

关键设计一句话：

- **协议层（rtsp）只负责“协商和状态”**，不碰媒体数据；
- **媒体层（media）负责“文件 → AU → RTP 包”**；
- **根 crate 的 `server.rs` 负责“把两边接起来，并决定往 TCP 还是 UDP 写”**。

---

## 2. 快速运行

### 2.1 构建与启动

```bash
cargo build

# 位置参数（向后兼容）：miniRtspServer [video_file] [audio_file]
./target/debug/miniRtspServer test.h265 test.aac
./target/debug/miniRtspServer test.h264 test.wav
./target/debug/miniRtspServer test.h265          # 只发视频

# 命名参数
./target/debug/miniRtspServer --bind 127.0.0.1 --port 8554 \
    --user admin --password 123456 --realm "rust rtsp-server" \
    --video test.h265 --audio test.aac --timeout 60
```

`--help` 列出全部选项。不传视频路径时默认用：

```text
$HOME/coder/rust/miniRtspServer/test.h265
```

注意这是 **home 目录下的绝对路径**，不是当前工作目录。

服务器启动时会：

1. 若未指定 `--bind`，通过 UDP `connect("8.8.8.8:80")` 获取本机出口 IP；
2. 监听 `<bind>:<port>`（默认 `5544`）；
3. 没有默认路由且未给 `--bind` 时，打印 `get local ip failed` 后退出；
   监听端口被占用等 bind 失败也只记录错误并退出。

离线环境/容器里用 `--bind 0.0.0.0` 或具体地址即可，不必改代码。

收到 Ctrl-C / SIGTERM 时会优雅关闭：把所有 Session 置为 `closed`，让 RTCP
任务发出 BYE，短暂等待后退出。

### 2.2 客户端地址

认证信息默认值（可用 `--user`/`--password`/`--realm` 覆盖，来自
`AuthConfig`，经 `Connection` 注入 `Router`，不再写死在 `router.rs`）：

```text
用户名：admin
密码：123456
realm：rust rtsp-server
```

播放地址示例：

```bash
ffplay -rtsp_transport tcp "rtsp://admin:123456@<server-ip>:5544/live"
ffplay -rtsp_transport udp "rtsp://admin:123456@<server-ip>:5544/live"

# 根路径等价，任选其一
ffplay -rtsp_transport tcp "rtsp://admin:123456@<server-ip>:5544/"
```

路径在这里就是 mountpoint。DESCRIBE 响应会带：

```text
Content-Base: rtsp://<server-ip>:5544/live/
a=control:track1
a=control:track2
```

客户端把相对 control 解析成 `/live/track1`、`/live/track2`，SETUP 发这两个地址。
服务端不限制 mountpoint 名字，但 SETUP 路径的最后一段必须是
`track1`/`video` 或 `track2`/`audio`；聚合 URL（`/live`）不能直接 SETUP，返回 404。

### 2.3 测试命令

根 `Cargo.toml` 加了 `[workspace]`（members `media`、`rtsp`，
`default-members` 含根包），所以根目录下直接跑就能覆盖三个包：

```bash
cargo build --workspace
cargo test --workspace        # media 79 + rtsp 23 + 根包 0
cargo clippy --workspace --all-targets
```

也可以单独测某个包（workspace 内 `-p` 可用，或进子目录）：

```bash
cargo test -p media
cargo test -p rtsp
```

当前测试基线：

| 包 | 结果 |
|---|---|
| `media` | 79 passed（含 NALU/PS/ADTS/WAV 流式/SDP/RTP/RTCP 单测） |
| `rtsp` | 23 passed（请求/响应、Transport、RTP-Info、auth、入站 interleaved 帧） |
| 根包 | 0 tests（入口与 accept 循环，靠端到端验证） |

CI（`.github/workflows/rust.yml`）用 `cargo build/test --workspace`，因此子包
测试不再被漏掉。

---

## 3. 三个 crate 的分工

```text
miniRtspServer/                 根 crate，二进制；Cargo workspace 根
├── src/main.rs                 启动、日志、命令行参数、本机 IP、信号处理
├── src/server.rs               连接生命周期、RTSP/RTP 任务、TCP/UDP 写路径
│
├── rtsp/                       协议 crate
│   ├── request.rs              RTSP 请求行/头部解析
│   ├── response.rs             RTSP 响应序列化
│   ├── connection.rs           读半端、WriterHandle 写任务、Session/AuthConfig 绑定
│   ├── router.rs               方法分发、认证、Session 校验
│   ├── handler.rs              OPTIONS/DESCRIBE/SETUP/PLAY/TEARDOWN
│   ├── transport.rs            Transport 头解析、UDP 端口对绑定（tokio socket）
│   └── auth.rs                 Basic/Digest、AuthConfig
│
└── media/                      媒体 crate
    ├── session.rs              Session、Track、TrackTransport、SDP 数据源
    ├── sdp.rs                  SDP 结构与序列化
    ├── ps.rs                   MPEG-PS 解复用、PS 视频/音频源
    ├── codec/
    │   ├── parse.rs            Annex-B NALU 切分（NaluScanner + 文件流式读取）
    │   ├── au.rs               NALU → AccessUnit 分组
    │   ├── bitstream.rs        bit reader
    │   └── sps.rs              H.264/H.265 SPS 解析（profile/level、VUI 帧率）
    ├── rtp/
    │   ├── rtp_packet.rs       RTP 头 + interleaved 封装
    │   ├── rtp_h264.rs         H.264 单 NAL / FU-A
    │   ├── rtp_h265.rs         H.265 单 NAL / FU
    │   └── rtp_audio.rs        音频 RTP 打包
    └── audio/
        ├── source.rs           音频源抽象与扩展名分派
        ├── wav.rs              WAV 流式解析、下混、增量重采样
        ├── g711.rs             A-law/µ-law 编解码与文件源
        └── aac.rs              ADTS 解析、AAC-hbr
```

依赖方向是单向的：

```text
root → rtsp → media
root → media
```

`rtsp` 依赖 `media` 是为了使用 `Session`、`SDP`、`TrackTransport`；
`media` 不依赖 `rtsp`，所以媒体打包逻辑可以单独测试。

---

## 4. 总体运行时架构

每来一条 RTSP TCP 连接，`Server::run` 会做五件事：

1. `accept` 连接，拆成读半端和写半端；
2. 把写半端交给一个**专职写任务**，其它任务只向它的 `mpsc` channel 投递完整的 `$` 帧（RTP 按单包投递）；
3. 创建一个 `Session`（只流式扫描视频参数集，不读整文件）；
4. 启动一个 RTSP 请求处理任务；
5. 启动视频发送任务；如果有音频，再启动音频发送任务。

```text
+--------------------------------------+
|             Server::run              |
|     TcpListener  <local-ip>:5544     |
+-------------------+------------------+
                    |  accept()
                    v
+----------------------------------------------------------------------------------+
|                                                                                  |
| RTSP request : OwnedReadHalf --> handle_client --> Router::route --> Handler     |
|                                                     |                            |
|                                                     v                            |
|                                             Session (Arc<Mutex<..>>)             |
|                                             |- fmtps / transports                |
|                                             |- track_urls                        |
|                                             |- sinks (video/audio)               |
|                                             |- audio_info                        |
|                                             `- tx_play: watch::Sender<PlayState> |
|                                                                                  |
| video task   : RtpSinkH264/H265 --> send_rtp --> TCP interleaved                 |
| audio task   : RtpSinkAudio     --> send_rtp --> TCP / UDP                       |
| rtcp task    : every 5s --> SR + SDES --> TCP rtcp channel / UDP rtcp port       |
| writer task  : mpsc<Vec<u8>> --> write_all(OwnedWriteHalf)，所有写操作串行化     |
|                                                                                  |
+----------------------------------------------------------------------------------+
```

图里刻意只用 ASCII 边框：终端里中文字符占两列，含中文的框线无法保证右边缘对齐。

### 4.1 控制面与数据面

| 平面 | 代码 | 职责 |
|---|---|---|
| 控制面 | `rtsp/*` | 读请求、认证、协商 Transport、生成 SDP、返回响应 |
| 数据面 | `media/*` + `server.rs` | 读文件、组 AU、打 RTP、按协商结果发送 |

控制面和数据面通过 `Session` 共享状态：

- `SETUP` 把 `TrackTransport` 写入 `Session`；
- `PLAY` 通过 `watch::Sender<PlayState>` 通知发送任务开始；
- `PAUSE` 把状态置为 `paused`，发送任务停在原地等待；
- `TEARDOWN` 把状态置为 `closed`，发送任务退出；
- 发送任务从 `Session` 读取每个 track 的 sink 和 transport。

### 4.2 写端为什么用一个专职写任务

TCP 模式下，RTSP 响应、RTP、RTCP 都写同一个 `OwnedWriteHalf`：

```text
RTSP 200 OK
$ <channel> <len> <RTP packet>
```

如果多个任务直接写，会交错成非法数据。旧实现用
`Arc<tokio::sync::Mutex<OwnedWriteHalf>>` 串行化，但锁会跨 `write_all().await`
持有：一个视频 AU 正在写时，RTSP 响应必须排队等锁（队头阻塞），连接多、
带宽小时尤其明显。

现在改为**单一 writer 任务**（`rtsp/src/connection.rs::WriterHandle`）：

```rust
let (tx, mut rx) = mpsc::channel::<Vec<u8>>(256); // 256 个 RTP 包，≤354KiB
tokio::spawn(async move {
    while let Some(buf) = rx.recv().await {
        if write_half.write_all(&buf).await.is_err() { break; }
    }
});
```

- 其它任务只 `writer.send(bytes).await` 投递**一个完整 `$` 帧**，从不直接碰 socket；
- TCP 的 RTP 路径按**单个 RTP 包**投递，而不是整个 AU：队列容量按消息条数
  计算，如果把关键帧 AU 作为一条消息，256 条积压会放大到几十甚至几百 MB；
  单包投递后上界是
  `256 × (1400 payload + 12 RTP 头 + 4 interleaved 头) = 362,496B ≈ 354KiB`；
  其中 1400 是保守的 payload 上限：以太网 MTU 1500 − IPv4 头 20 − UDP 头 8
  = 1472，再减 RTP 头 12 后理论上限 1460，取 1400 留 60 字节给 IP 选项、
  PPPoE/VPN 等封装；它不是路径 MTU 探测结果；
- `send_rtp` 对超过 `RTP_MAX_PACKET_SIZE`（1412B）的包返回 `InvalidData`；
  `InterleavedOutput` 用 `u16::try_from` 检查长度，避免 16 位长度字段静默截断。
  这两道检查让 354KiB 成为硬上界，而不只是打包器的约定；
- 帧之间天然不会交错；channel 满时 `send` 背压，挡住过快的生产者；
- 没有跨任务锁，RTSP 响应和 RTP 只按投递顺序（FIFO）写，不再互相等锁；
- writer 任务因写失败退出后，所有 `send` 立刻拿到 `BrokenPipe`，发送任务停止。

UDP 模式不共享 TCP 写端。sink 只产生裸 RTP 包：TCP 由 `InterleavedOutput` 加 `$` 头后投递 writer；UDP 由 `PacketBuffer` 收集后用 `tokio::net::UdpSocket::send_to` 逐包 `.await` 发出。

### 4.3 `OwnedWriteHalf` 是什么

它是 **tokio 对 TCP 连接写半端的类型**，来自：

```rust
let (read_half, write_half) = stream.into_split();
//     OwnedReadHalf   OwnedWriteHalf
```

几个容易混淆的点：

1. **它不是一个独立的 socket**
   TCP 是全双工的一条连接，`into_split` 只是把同一个 socket 的读、写能力拆成两个对象，底层仍是同一个 fd。两个半端通过引用计数共享 socket，任意一半 drop 都不会立刻关闭连接，直到两半都 drop（或显式 `shutdown`）。

2. **`Owned` 表示“持有所有权”，可以移进任务**
   `TcpStream::split(&mut self)` 返回的是借用版 `ReadHalf<'_>`/`WriteHalf<'_>`，生命周期绑在 `stream` 上，不能 `tokio::spawn`（spawn 要求 `'static`）。
   `into_split()` 返回 `OwnedReadHalf`/`OwnedWriteHalf`，拥有所有权，所以可以直接 move 进独立任务：

   ```rust
   tokio::spawn(async move { handle_client(connection).await });
   tokio::spawn(async move { run_track(session, writer, Track::Video).await });
   ```

3. **为什么要拆**
   读循环会阻塞在 `read_line` 上等下一个 RTSP 请求；如果同一个对象既读又写，就没法在等待请求的同时推送 RTP。拆开后：
   - 读半端给 `BufReader::read_line` 解析 RTSP；
   - 写半端给 `AsyncWriteExt::write_all` 写响应和 RTP。

4. **为什么交给专职写任务**
   写半端有四个潜在生产者：RTSP 响应、视频 RTP、音频 RTP、RTCP。它们在不同任务里，都需要 `&mut self` 才能 `write_all`。与其让四个任务抢一把跨 `await` 的锁，不如把 `OwnedWriteHalf` move 进唯一的 writer 任务，其余任务只持有 `mpsc::Sender<Vec<u8>>`（`WriterHandle` 可 `Clone`）。这样既没有锁竞争，也不存在 guard 跨 await 的 `Send` 问题。

5. **`write_all` 不保证消息边界**
   它只保证“要么写完，要么报错”。RTP interleaved 帧 `$ <channel> <len> ...` 必须整帧一次写入，否则可能和其它帧的字节交错。当前实现为每个 RTP 包单独拼一条 `$` 帧、作为一条 channel 消息投递，writer 对每条消息调用一次 `write_all`。不要按 AU 聚合：队列按消息条数限容，整 AU 消息会把内存放大 256 倍。

6. **关闭语义**
   `TEARDOWN` 只停发送任务；真正的连接关闭发生在客户端断开或任务退出、半端被 drop 时。读半端读到 `Ok(0)` 就表示对端关闭，`handle_client` 返回；随后 `Session::teardown()` 把 `closed` 广播给所有发送任务，任务退出并 drop 自己的 `WriterHandle`，channel 关闭后 writer 任务也随之结束。

---

## 5. 连接生命周期与 RTSP 交互

### 5.1 启动阶段

`src/server.rs::run`：

```text
listener.accept()
  ├─ stream.into_split()
  ├─ writer = WriterHandle::spawn(write_half)      // 单一写任务 + mpsc
  ├─ (tx_play, _rx) = watch::channel(PlayState::default())
  ├─ session = Session::new(..., tx_play, timeout).await   // 失败则只断这条连接
  ├─ has_audio = session.has_audio()
  ├─ spawn handle_client(Connection)              // 结束/超时后 teardown + 注销
  ├─ spawn run_track(session, writer, Track::Video)
  ├─ if has_audio: spawn run_track(session, writer, Track::Audio)
  └─ spawn run_rtcp(session, writer)
```

`Session::new` 是 **async** 的，在连接建立时就会：

- 先按文件头判断视频文件是不是 MPEG-PS：是则用 `ps::probe` 扫 PSM 和参数集，
  得到 H.264/H.265 与内嵌音频编码；不是则走裸流扫描；
- 用 `NaluIterator`（或 `PsVideoSource`）流式扫描视频开头，收集 SPS/PPS 或
  VPS/SPS/PPS，不会把整个文件读进内存；
- 根据参数集判断 H.264 还是 H.265；
- 创建对应的视频 `RtpSink`，sink 只保存文件路径或 NALU 源，PLAY 后按块流式读取；
- 如果传了音频文件（或 PS 内嵌音频），打开音频源（AAC/WAV/G.711/PCM 都按块
  流式读取），创建 `RtpSinkAudio`；
- 生成 session id（10 位数字）。

注意：**参数集解析和音频源是在连接建立时完成的，不是在 PLAY 时。**
视频文件打不开或找不到参数集会返回 `io::Result::Err`，accept 循环只记录日志
并断开这条连接，不再 `unwrap()` panic 整个进程；音频文件打不开则只记录错误，
该连接继续以“仅视频”模式工作。

视频流全程只保留一个读缓冲：`NaluIterator` 每次从 `tokio::fs::File` 读一块，
在缓冲里拼出完整 NALU 后就交给上层；NALU 可以跨多次 `read`，长度不受块大小
限制。循环播放时 `seek(0)` 回到文件头。这样内存占用与视频文件大小无关，长
录像也能直接作为源。

### 5.2 典型 RTSP 流程

```text
客户端                                     服务器
  │                                          │
  │ OPTIONS ────────────────────────────────>│ 200，Public: OPTIONS, DESCRIBE,
  │                                          │      SETUP, TEARDOWN, PLAY
  │                                          │
  │ DESCRIBE ───────────────────────────────>│ 200，application/sdp
  │<─────────────────────────────────────────│     m=video ... track1
  │                                          │     m=audio ... track2
  │                                          │
  │ SETUP track1 ───────────────────────────>│ 解析 Transport
  │<─────────────────────────────────────────│ 200，Transport: ...;ssrc=...
  │                                          │ 记录 track_urls["video"]
  │                                          │ 记录 transports["video"]
  │                                          │
  │ SETUP track2 ───────────────────────────>│ 同上，音频
  │<─────────────────────────────────────────│
  │                                          │
  │ PLAY ───────────────────────────────────>│ 生成 RTP-Info
  │<─────────────────────────────────────────│ 200，RTP-Info: url=...;seq=0;rtptime=0
  │                                          │ 响应写完后 tx_play=true
  │<════════ RTP（视频/音频）════════════════│ 发送任务开始
  │                                          │
  │ TEARDOWN ───────────────────────────────>│ tx_play=false
  │<─────────────────────────────────────────│ 200
```

关键顺序在 `router.rs`：

```rust
let text: String = handler.handle(&req).into();
writer.send(text.into_bytes()).await;   // 先把响应投递进 writer 队列
if matches!(req.method, Method::Play) {
    session.play();                     // 再放行 RTP
}
```

writer 任务按 channel 的 FIFO 顺序写，所以 `200 OK` 一定先于 PLAY 之后的第一个
RTP 帧写出。

如果先 `play()` 再写响应，RTP 可能抢在 `200 OK` 前面到达，客户端会认为流没有建立。

### 5.3 每个连接一个 Session

`Session` 是在 `accept` 时创建的，不是根据 RTSP `Session` 头查找的。

这意味着：

- 同一个客户端建立两条 TCP 连接，会得到两个独立 Session；
- 服务器不接受“拿别人连接上的 Session id”来操作：`SETUP` 以外的
  请求会校验 `Session` 头（只取分号前的 id），不匹配返回 `454 Session Not Found`；
- 每条连接有**空闲超时**（默认 60s，`--timeout` 可配）。超时规则：
  - 未播放/暂停：`read_request` 用 `tokio::time::timeout` 包住，超时即
    `teardown()` 并断开——客户端没有保活请求就会被清理；
  - 播放中：客户端本来只收 RTP/RTCP、不发 RTSP 请求，因此**不计空闲超时**，
    否则正常播放满一个 timeout 就会被服务端踢掉；对端真正断开时
    `read_line` 返回 `Ok(0)`，照常清理。

---

## 6. Session：连接内的共享状态

`media/src/session.rs` 的 `Session` 是控制面和数据面的交汇点。

| 字段 | 类型 | 作用 |
|---|---|---|
| `session_name` | `&str` | 固定 `"session"` |
| `session_id` | `String` | 10 位随机数字，SETUP 响应回显 |
| `sinks` | `HashMap<String, Arc<tokio::sync::Mutex<Box<dyn RtpSink>>>>` | 每路媒体的 sink，key 为 `"video"` / `"audio"` |
| `audio_info` | `Option<AudioTrackInfo>` | 音频编码、采样率、payload type、fmtp |
| `fmtps` | `HashMap<String, Fmtp>` | SDP 用的 H.264/H.265/AAC 参数 |
| `rtpmaps` | `HashMap<String, RtpMap>` | 预留的 rtpmap 表（当前 SDP 生成未使用） |
| `video_file` | `Option<Arc<String>>` | 视频文件路径（sink 播放时用 `tokio::fs::File` 流式读取） |
| `audio_file` | `Option<Arc<String>>` | 音频文件路径（音频源自己按块流式读取） |
| `track_urls` | `HashMap<String, String>` | SETUP 时客户端使用的 track URL，PLAY 的 RTP-Info 要用 |
| `transports` | `HashMap<String, TrackTransport>` | 每个 track 协商出的 TCP/UDP 方式 |
| `peer_ip` | `IpAddr` | RTSP TCP 连接的对端 IP，UDP 发送目标 |
| `tx_play` | `watch::Sender<PlayState>` | PLAY/PAUSE/TEARDOWN 状态广播 |
| `timeout` | `Duration` | 连接空闲超时，SETUP/PLAY/TEARDOWN 的 `Session: ...;timeout=` 引用 |

### 6.1 Track 判定

`Track::from_url` 只看 URL 路径的**最后一段**，不再做子串匹配：

```text
.../track1 或 .../video  → Video
.../track2 或 .../audio  → Audio
其它                     → None（SETUP 返回 404）
```

绝对 URL、相对路径、带 query/fragment 的写法都支持，例如
`rtsp://host:5544/live/track2?x=1`。这样 mountpoint 里出现 `audio`
也不会误判；聚合 URL（`/live`）不能直接 SETUP。

SDP 里约定：

```text
a=control:track1   → 视频
a=control:track2   → 音频
```

DESCRIBE 响应会带 `Content-Base: rtsp://host:5544/<mountpoint>/`，
客户端据此把相对 control 解析到同一个 mountpoint 下。

### 6.2 TrackTransport

`TrackTransport` 有两种形态：

```rust
enum TrackTransport {
    Tcp { rtp_channel: u8, rtcp_channel: u8 },
    Udp {
        client_rtp_port: u16,
        client_rtcp_port: u16,
        server_rtp_port: u16,
        server_rtcp_port: u16,
        rtp_socket: Arc<UdpSocket>,
        rtcp_socket: Arc<UdpSocket>,
    },
}
```

它同时承担三件事：

1. `SETUP` 响应里生成 `Transport` 头；
2. 发送任务据此选择 TCP 写半端或 UDP socket；
3. 保存 UDP 的客户端/服务端端口。

`rtcp_socket` 目前只绑定、不读写。

### 6.3 SSRC

写死的两个值：

```rust
pub const VIDEO_SSRC: u32 = 12345678;
pub const AUDIO_SSRC: u32 = 12345679;
```

每个连接、每个 track 都用同一个 SSRC。局域网单客户端没问题，但如果同一客户端同时接收多个连接，SSRC 会冲突。

---

## 7. RTSP 协议层

### 7.1 请求解析

`rtsp/src/request.rs` 是一个很轻量的文本解析器：

- 按行读，直到空行；
- 包含 `"RTSP"` 的行当作请求行；
- 含 `": "` 的行当作 header；
- 其它行当作 body。

限制：

- header 必须写成 `Key: Value`（冒号后要有空格），`CSeq:1` 会解析失败；
- 不支持 compact header；
- 不处理 `Content-Length`，也不读取请求体；
- `CSeq`/`Session` 等头部按大小写敏感查找，除 `SetupHandler`/`PlayHandler` 里的 `header_value` 做了大小写兼容。

### 7.2 方法分发

`Router::get_handler`：

| 方法 | Handler | 状态 |
|---|---|---|
| OPTIONS | `OptionsHandler` | 正常 |
| DESCRIBE | `DescribeHandler` | 正常 |
| SETUP | `SetupHandler` | 正常 |
| PLAY | `PlayHandler` | 正常 |
| PAUSE | `PauseHandler` | 正常（停发，可再 PLAY 恢复） |
| TEARDOWN | `TeardownHandler` | 正常 |
| ANNOUNCE | `NotSupportedHandler` | 501 Not Implemented |
| 未知方法 | `NotSupportedHandler` | 501 Not Implemented |

`OPTIONS` 返回的 `Public` 头：

```text
OPTIONS, DESCRIBE, SETUP, PLAY, PAUSE, TEARDOWN
```

未支持的方法统一返回 `501`，不再用 `todo!()` 让连接任务 panic。

PAUSE 只把 `PlayState` 置为 `paused`，发送任务停在原地、不消费 AU；再次 PLAY 后 `ticker.reset()` 继续，因此不会跳帧也不会重发。TEARDOWN 把状态置为 `closed`，任务永久退出。

### 7.3 认证

流程在 `Router::route`：

1. 如果请求带 `Authorization`：
   - `Basic`：Base64 解出 `user:pass`，和 `AuthConfig`（由启动参数注入）比较；
   - `Digest`：用 MD5 计算 HA1/HA2/response（realm 取 `AuthConfig.realm`），和客户端值比较；
   - 其它 scheme / 解析失败 / 缺字段：按认证失败处理。
2. 如果没有 `Authorization` 且方法不是 `OPTIONS`：
   - 返回 `401 Unauthorized`，附带 `WWW-Authenticate: Digest ...`。
3. 认证失败：
   - 统一返回 `401`（不再只打日志让客户端挂起），连接保持，客户端可带凭据重试。
4. 日志里 `Authorization` 头在 debug 输出中被替换为 `<redacted>`，
   info 级别只打 method + URL。

Digest 的当前实现只验证 `response`，没有校验：

- nonce 是否由服务器发出；
- nonce 是否过期；
- `qop`/`nc`/`cnonce`；
- `uri` 是否与请求一致；
- `realm` 是否匹配。

因此它是“能完成握手”的最小实现，不是安全实现。Basic 也被接受，但服务器只主动发 Digest challenge。

### 7.4 SETUP：Transport 协商

`SetupHandler` 做这些事：

```text
1. 从 URL 判断 track
2. 如果是音频且没有音频源 → 404
3. 记录 track_url（PLAY 的 RTP-Info 要用）
4. 读 Transport 头，没有 → 461
5. 解析 Transport
6. 生成 TrackTransport
7. 写入 Session
8. 返回 200 + Transport + Session
```

`transport.rs` 的解析规则：

| 输入 | 结果 |
|---|---|
| 含 `multicast` | 拒绝（`None`） |
| 含 `RTP/AVP/TCP` 或 `interleaved=` | TCP，解析 `interleaved=a-b` |
| 含 `RTP/AVP` 且有 `client_port=a-b` | UDP |
| 含 `RTP/AVP` 但没有 `client_port` | 拒绝 |
| `client_port=0-...` | 拒绝 |

TCP 的默认通道：

- 视频：`0-1`
- 音频：`2-3`

如果客户端明确写了 `interleaved=`，就用客户端的值。

UDP 端口对由 `bind_udp_pair` 分配：

```text
bind 0.0.0.0:0          → 得到随机端口 P
bind 0.0.0.0:(P+1)      → 作为 RTCP
失败则重试，最多 64 次
```

服务端返回：

```text
RTP/AVP;unicast;client_port=5000-5001;server_port=P-P+1;ssrc=...
```

#### UDP 端口协商时序

```text
客户端                                          服务端
  | SETUP track1                                     |
  | Transport: RTP/AVP;unicast;                      |
  |            client_port=5000-5001                 |
  |------------------------------------------------->|
  | parse_transport()  -> Udp                        |
  | build_udp_transport(5000, 5001)                  |
  |   bind_udp_pair():                               |
  |     bind 0.0.0.0:0    -> P                       |
  |     bind 0.0.0.0:P+1  -> RTCP                    |
  | Session.transports["video"]                      |
  |   = Udp { rtp: P, rtcp: P+1 }                    |
  |                                                  |
  |<-------------------------------------------------|
  | 200 OK                                           |
  | Transport: RTP/AVP;unicast;                      |
  |            client_port=5000-5001;                |
  |            server_port=P-P+1;ssrc=1234           |
  |                                                  |
  | PLAY                                             |
  |------------------------------------------------->|
  |<-------------------------------------------------|
  | RTP   从 P    发往 client_ip:5000                |
  | RTCP  从 P+1  发往 client_ip:5001                |
```

谁负责什么：

| 值 | 谁决定 | 说明 |
|---|---|---|
| `client_port` | 客户端 | 客户端监听 RTP/RTCP 的端口，由客户端先 bind，再在 SETUP 里告诉服务器 |
| `server_port` | 服务端 | 由 `bind_udp_pair()` 动态分配，返回在 SETUP 响应里 |
| 发送目标 IP | 服务端 | 取 RTSP TCP 连接的对端 IP（`Session.peer_ip`），不看 SDP 的 `c=` 行 |
| 接收方向 | 双向 | 服务端不主动 bind 客户端的端口，只往 `client_port` 发 |

几个实现细节：

- **端口对必须相邻**：`bind_udp_pair` 先 `bind :0` 拿到随机端口 P，再尝试 `bind P+1`；失败就重试，最多 64 次。这样客户端可以用 `client_port` 和 `client_port+1` 推断 RTCP。
- **只给一个端口时**：`Transport: ...;client_port=5000` 会被解析成 `5000-5001`（`parse_pair_u16` 在缺少第二个值时用 `first+1`）。
- **`client_port=0` 被拒绝**：返回 461。这是为了兼容“先占位、后补端口”的客户端写下的占位值，但当前实现没有实现延迟绑定（late binding）。
- **每个 track 一对独立端口**：视频 SETUP 和音频 SETUP 各自调用一次 `build_udp_transport`，得到两组 `server_port`。
- **RTP 源端口 = `server_port`**：客户端通常按 `server_port` 过滤；某些 NAT 场景下需要 symmetric RTP（从收到包的端口回发），当前实现没有做。
- **RTCP socket 已就绪**：`server_rtcp_port` 已绑定，SR/SDES/BYE 从这里发往 `client_rtcp_port`；客户端发来的 RR 会被读循环完整消费，但内容不解析。

改动端口相关行为时要同步改三处：`transport.rs`（解析/分配）、`handler.rs`（返回 Transport 头）、`server.rs`（发送目标）。

### 7.5 PLAY：RTP-Info

`PlayHandler` 不启动发送任务，只做两件事：

1. 根据 `Session.track_urls` 生成 RTP-Info；
2. 返回 `Range: npt=0.000-`、`Scale: 1.000`。

RTP-Info 的格式：

```text
url=rtsp://host/track1;seq=0;rtptime=0,url=rtsp://host/track2;seq=0;rtptime=0
```

为什么可以直接写 0：

- 每个连接新建 sink；
- `RtpPacket` 初始 `sequence_number = 0`、`timestamp = 0`；
- 音频 sink 同样从 0 开始。

所以 `seq=0;rtptime=0` 与发送端实际起点一致。

`rtp_info_url` 负责 URL 补全：

- SETUP 时客户端用绝对 URL → 原样返回；
- SETUP 时用相对路径且有 `Host` 头 → 拼成 `rtsp://host/path`；
- 没有 Host → 返回相对路径；
- 完全没有 URL → 回退到 `track1`。

### 7.6 DESCRIBE / TEARDOWN

- `DESCRIBE`：调用 `Session::generare_sdp()`（函数名拼写是 `generare`），返回 `application/sdp`，并按请求 URL 生成 `Content-Base`（统一以 `/` 结尾、去掉 userinfo/query）。
- `TEARDOWN`：调用 `session.teardown()`，把 `tx_play` 置为 `false`，发送任务退出；响应里回显 session id。

`TEARDOWN` 之后同一条连接再 `PLAY`，发送任务已经退出，不会重新启动。当前没有实现“重新 PLAY”。

### 7.7 响应序列化

`RtspResponse` 的特点：

- 状态码到状态文本的映射是手写的；
- 有 body 时自动加 `Content-Length`；
- header 用 `LinkedHashMap` 保持插入顺序；
- `headers()` 内部 `unwrap()`，所以构造无 header 的响应再序列化会 panic。

---

## 8. 视频链路：文件 → AU → RTP

这是整个项目最值得读的部分。

```text
File（tokio::fs::File 按块流式读取）
  │  NaluIterator（跨块拼 NALU，按 Annex-B start code 切分）
  ▼
Vec<u8> NALU 流
  │  AuIterator（按“一幅图像的第一个 slice”分组）
  ▼
AccessUnit { nalus, is_idr, is_irap }
  │  RtpSinkH264 / RtpSinkH265
  ▼
RTP packet（单个 NAL 或 FU 分片）
  │  RtpPacket::write_to(&mut dyn RtpOutput)
  ▼
裸 RTP 包
  │  send_rtp
  ├─ TCP：InterleavedOutput 每个包加 `$` 头，单独入队，writer 一次 write_all
  └─ UDP：PacketBuffer 逐包 send_to
```

### 8.1 NALU 读取：`codec/parse.rs`

`NaluIterator` 的逻辑（流式）：

1. `NaluIterator::open()` 用 `tokio::fs::File::open` 打开文件，只保留一个
   64 KiB 的读缓冲，不读整文件；
2. 每次 `next_nalu()` 在累积缓冲里找 `00 00 01` 或 `00 00 00 01`：
   - 有下一个 start code：切出中间的字节作为一条 NALU；
   - 没有下一个：继续 `read` 追加数据，直到 NALU 完整；
3. 缓冲里连 start code 前缀都没有的字节会被丢弃，避免无 start code 的病态
   文件无限累积；
4. 文件结束：
   - 先把缓冲里最后一条 NALU 吐出；
   - `infinite = true`：`seek(0)` 回到文件头继续；
   - `infinite = false`：返回 `None`。

一次 `next_nalu()` 内最多回卷一次：空文件或整段都扫不到 start code 时直接
返回 `None`，不会忙循环。`Arc<String>` 路径让多个连接共享同一路径，但每个
sink 打开自己的文件句柄和读缓冲。

切分逻辑抽在 `NaluScanner` 里：它只负责 `push` 字节、`pop` 完整 NALU，
`NaluIterator` 负责文件 I/O，`ps::PsVideoSource` 负责喂 PES payload，两者
共用同一套 start code/trim/EOF 处理。

它只处理 Annex-B：

```text
00 00 00 01 67 ...   SPS
00 00 00 01 68 ...   PPS
00 00 00 01 65 ...   IDR slice
```

不支持 AVCC/length-prefixed 格式，也不支持 MP4。

**已知边界问题**：

- 单条 NALU 的长度只受内存限制；超长 NALU（如超大 IDR 帧）会在读缓冲里
  临时占用对应大小的内存，这是切分完整 NALU 所必需的。
- 误传非 Annex-B 文件时，回卷一次仍找不到 start code 就结束，不会忙循环。

### 8.2 AU 分组：`codec/au.rs`

裸 Annex-B 码流没有显式的“帧结束”标志，所以需要根据 slice 判断帧边界。

`AuIterator` 的规则：

```text
遇到 VCL NAL：
  ├─ 是“一幅图像的第一个 slice” → 开始一个新 AU
  │    ├─ 把 pending_nvcl（SPS/PPS/SEI/AUD）放进新 AU
  │    ├─ 加入当前 slice
  │    └─ 如果当前已有 AU，把它返回
  ├─ 不是第一个 slice → 追加到当前 AU（多 slice 帧）
  └─ 当前没有 AU → 防御性地当成新 AU

遇到非 VCL NAL：
  ├─ H.265 suffix SEI（type 40）且当前有 AU → 追加到当前 AU
  └─ 其它（SPS/PPS/SEI/AUD）→ 暂存到 pending_nvcl，属于下一个 AU
```

“第一个 slice”的判断：

- H.264：`first_mb_in_slice == 0`，编码后的第一个 bit 是 1，即 `nalu[1] & 0x80 != 0`；
- H.265：`first_slice_segment_in_pic_flag` 是 slice header 第一个 bit，即 `nalu[2] & 0x80 != 0`。

这套规则能正确处理：

- 一帧一个 slice；
- 一帧多个 slice；
- SPS/PPS/SEI 出现在帧前；
- H.265 suffix SEI 属于当前帧；
- AUD 出现在帧前。

### 8.3 参数集缓存与 IDR 补齐

`AuIterator` 内部维护最近见过的 VPS/SPS/PPS：

```rust
struct ParamSetCache {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}
```

为什么需要它：

- 服务器起播时会跳过文件开头直到第一个 IDR；
- 如果 SPS/PPS 在被跳过的部分，sink 就看不到它们；
- 客户端没有参数集，无法解码 IDR。

因此 `start_au` 里有一个补齐逻辑：

```text
如果当前 AU 是 IDR，且 AU 里一个参数集都没有：
    按 H.264: SPS, PPS
    按 H.265: VPS, SPS, PPS
    从缓存取最近一份，插入到 AU 中
```

补齐时插入位置会跳过开头的 AUD：

```text
AUD, SPS, PPS, IDR   ← 补齐后参数集在 AUD 之后
```

如果码流本身已经是 `SPS, PPS, AUD, IDR`，参数集已经在 AU 里，不会触发补齐。

限制：

- 只有“一个参数集都没有”时才补；
- 如果 IDR 带了 SPS 但缺 PPS，不会补 PPS；
- 缓存只保留每个种类的最新一份，不区分 ID。

### 8.4 起播找 IDR

`RtpSinkH264/H265` 在第一次 `handle_next` 时（PLAY 之后）打开文件：

```text
从文件开头读 AU
  ├─ 是 IDR → 缓存为第一个 AU
  └─ 不是   → 丢弃，最多丢 MAX_START_SKIP_AUS = 1000 个
```

这段逻辑在 `codec/au.rs::AuIterator::skip_to_first_idr`。

1000 个 AU 在 25fps 下约 40 秒。

如果 1000 个 AU 内没有 IDR：

```text
打印 warning，从当前位置继续
```

注意此时触发上限的那个 AU 已经被消费掉，不会发送；并且后续可能从 P/B 帧开始，客户端无法解码。

另外，这里只认 `is_idr`：

- H.264：type 5；
- H.265：type 19/20。

H.265 的 CRA（type 21）是 IRAP，可以作为解码起点，但不会被这里接受。如果 H.265 文件以 CRA 开头，服务器会继续找 IDR，找不到就可能在非关键帧起播。

### 8.5 H.264 打包

`RtpSinkH264::send_nalu`：

#### 单个 NAL

如果 NAL payload `nalu.len() <= RTP_MAX_PAYLOAD_SIZE`（1400）：

```text
RTP payload = 原始 NAL（包含 NAL header）
marker = 该 NAL 是否是 AU 的最后一个 NAL
```

#### FU-A 分片

如果 NAL payload 超过 1400 字节：

```text
每个 RTP 包 payload：
  FU indicator (1B): F|NRI|28
  FU header    (1B): S|E|R|原始 NAL type
  数据          (最多 1398B)
```

- `S=1` 在第一片；
- `E=1` 在最后一片；
- 中间片都为 0；
- `marker` 只在“最后一片且该 NAL 是 AU 最后一个 NAL”时为 1。

例子：一个 3000 字节的 IDR（type 5，NRI=3）：

```text
第 1 片: 7C 85 <1398B>   S=1
第 2 片: 7C 05 <1398B>
第 3 片: 7C 45 <204B>    E=1, marker=1（如果它是 AU 最后一个 NAL）
```

其中：

```text
0x7C = (0x65 & 0xE0) | 28
0x85 = 0x80 | 0x05
0x45 = 0x40 | 0x05
```

#### 时间戳

`handle_au` 在发完一个 AU 的所有 NAL 后，用**分数累加器**精确推进时间戳：

```rust
// 每帧累加 clock_rate * den，再整除 num 得到时间戳
timestamp_acc += clock_rate * frame_rate.den;
timestamp = timestamp_acc / frame_rate.num;   // 25.75fps → 3495 / 3496 交替
```

不用 `frame_rate.ticks(clock_rate)`（四舍五入），因为非整数帧率（如 25.75fps 的
`90000 * 4 / 103 = 3495.1456`）若每帧都四舍五入成 3495，视频时钟会以约 0.0042%
的速率越走越慢，长期累积成音视频漂移。分数累加让 103 帧恰好回到 360000
（88×3495 + 15×3496），零累积误差。

`frame_rate` 在 `Session::new` 确定，优先级是：SPS VUI timing info → PS PSM
的 `0x2A` 描述符 → 默认 25fps。同一 AU 内所有 NAL、所有 FU 分片共用一个时间戳。

### 8.6 H.265 打包

和 H.264 类似，但 NAL header 是 2 字节，FU 类型是 49。

单 NAL：

```text
RTP payload = 原始 NAL（2 字节 header + 数据）
```

FU 分片：

```text
FU indicator (2B):
  byte0 = (nalu[0] & 0x81) | (49 << 1)   // 保留 F 和 LayerId 高位
  byte1 = nalu[1]                         // 保留 LayerId 低位和 TID
FU header (1B):
  S|E|原始 6-bit NAL type
数据 (最多 1397B)
```

例子：3000 字节的 IDR（type 19）：

```text
第 1 片: 62 01 93 <1397B>   S=1
第 2 片: 62 01 13 <1397B>
第 3 片: 62 01 53 <206B>    E=1
```

其中：

```text
0x62 = (0x26 & 0x81) | (49 << 1)
0x93 = 0x80 | 19
0x53 = 0x40 | 19
```

### 8.7 marker 与时间戳的完整例子

假设一个 H.264 AU：

```text
[SPS, PPS, IDR(3000B)]
```

RTP 输出：

```text
seq  ts    marker  payload
0    0     0       SPS
1    0     0       PPS
2    0     0       IDR FU-A 第 1 片 (S=1)
3    0     0       IDR FU-A 第 2 片
4    0     1       IDR FU-A 第 3 片 (E=1)
```

下一帧：

```text
seq  ts    marker  payload
5    3600  1       P 帧（假设单 NAL）
```

客户端看到 `marker=1` 就知道一个 AU 结束了，可以用同一个时间戳渲染这一帧。

### 8.8 视频链路的已知限制

1. **无帧率信息时回退 25fps**
   帧率优先取 SPS 的 VUI：H.264 用 `time_scale / (2 * num_units_in_tick)`，
   H.265 用 `time_scale / num_units_in_tick`。PS 文件可以再用 PSM `0x2A`
   描述符兜底；两者都没有时用默认 25fps，时间戳步进和发送节拍可能与
   实际内容不符。

2. **不解析 PTS/DTS**
   AU 按解码顺序输出，时间戳按“第几个 AU”递增。
   如果文件含 B 帧，显示顺序和解码顺序不同，时间戳会错。

3. **参数集变化不更新 SDP**
   SDP 里的 `sprop-parameter-sets` 来自文件开头；中途换参数集时，SDP 仍然是旧的。

4. **无 start code 文件会忙循环**
   见 8.1（大 NALU 跨块截断已随增量缓冲修复）。

### 8.9 PS（MPEG-PS）容器

监控录像和 GB28181 常把音视频封在 MPEG-PS 里。`media/src/ps.rs` 只拆容器，
不重新编码：视频 PES 拼成 Annex-B 后仍走 `AuIterator` / `RtpSinkH264/H265`，
音频直接产出编码帧交给 `RtpSinkAudio`。

识别方式看文件头，不看扩展名：

```text
前 64KB 内出现 00 00 01 BA（pack header）→ PS
开头的私有头（如海康 40 字节 IMKH）会自动跳过
```

不能只看第一个 `00 00 01`：私有头内部也可能含有 `00 00 01` 字节，真正的
pack header 可能在它后面。裸 Annex-B 不会被误判成 PS，因为 NAL header 的
`forbidden_zero_bit` 必为 0，`00 00 01` 后不可能是 `0xBA`，且 emulation
prevention 保证 payload 里不出现 `00 00 01`。

PSM（`00 00 01 BC`）里的 `stream_type` 决定编码：

| 类型 | stream_type | stream_id |
|---|---|---|
| H.264 | 0x1B | 0xE0–0xEF |
| H.265 | 0x24 | 0xE0–0xEF |
| G.711 A-law | 0x90 | 0xC0–0xDF |
| G.711 µ-law | 0x91 | 0xC0–0xDF |
| ADTS AAC | 0x0F | 0xC0–0xDF |

解析要点：

- 同时兼容 MPEG-2 pack header（14 字节 + stuffing）与 MPEG-1（12 字节）；
- 视频大帧的 `PES_packet_length` 可能为 0，此时 payload 延伸到下一个
  `00 00 01` + `>= 0xB9` 的容器起始码。H.264/H.265 NAL 头一定 `< 0x80`，
  不会误判成容器边界；
- 普通 PES 去掉 `PES_header_data_length` 指示的可选头后取 payload；
- PSM 条目以 `es_map_length` 为界，私有尾部字节不会越界解析。

PSM 里的描述符分两类：

| tag | 归属 | 说明 |
|---|---|---|
| `0x2A` | 标准 `AVC timing and HRD descriptor`（ISO/IEC 13818-1 Table 2-45 / 2-93） | 32 位 `num_units_in_tick`，`fps = 90000 / (2 × num_units_in_tick) = 45000 / num_units_in_tick`；SPS 无 VUI 时兜底 |
| `0x40` / `0x41` / `0x80` | User Private（64~255） | BASIC（公司/时间）、DEVICE（设备 ID）、加密信息 |
| `0x42` / `0x44` | User Private | VIDEO（编码器/宽高等）、VIDEO_CLIP（裁剪框） |
| `0x43` | User Private | AUDIO（帧长/声道/采样率/码率） |

`0x2A` 末尾的海康扩展字节（宽高 / 8 等）超出标准 7 字节 payload，解析时忽略。
PES 层的 `PRIVATE_STREAM_1`(`0xBD`) / `PRIVATE_STREAM_2`(`0xBF`) 是私有数据流，
同样跳过。

`PsReader` 用 `BytesMut` 只保留一个读缓冲和当前 PES：`consume` 是 O(1)，
PES payload 用 `split_to` 切成 `Bytes` 视图，不复制；音频源跳过视频 PES 时
只跳不拆。文件多大内存都不涨，循环播放时 `seek(0)` 回到开头并清空 PSM/缓冲。
`PsVideoSource` 复用了 `parse.rs` 里抽出的 `NaluScanner`；`PsAudioSource` 把
G.711 按 160 字节（20ms @ 8kHz）切帧，AAC 按 ADTS 帧长切并去掉 ADTS 头。

`Session::new` 的行为：

- 视频文件是 PS 时，用探测到的参数集生成 fmtp，帧率优先 SPS VUI，其次
  PSM `0x2A` 的 `num_units_in_tick`，都没有才用 25fps；
- PS 内嵌音频默认自动挂载；
- 显式 `--audio` 优先于内嵌音频；
- 没有 PSM 时音频按码流猜：有 ADTS syncword 当 AAC，否则按监控设备最常见的
  G.711 A-law。

已知限制：不解析 PES 的 PTS/DTS（和裸流一样按 AU 计数）；只取第一条受支持
的音频流；`PRIVATE_STREAM_1` 等私有数据不解析。

---

## 9. 音频链路：文件 → 编码帧 → RTP

音频和视频是两条完全独立的管线，只共享 `send_rtp` 和 `Session`。

```text
音频文件
  │  open_audio_source（按扩展名分派）
  ▼
Box<dyn AudioSource>
  │  next_frame()
  ▼
AudioFrame { data, samples, au_header }
  │  RtpSinkAudio::handle_next()
  ▼
RTP packet（G.711 一包；AAC 可能多包）
  │  send_rtp
  ▼
TCP / UDP
```

### 9.1 音频源抽象

`audio/source.rs`：

```rust
pub trait AudioSource: Send {
    fn info(&self) -> &AudioTrackInfo;
    fn next_frame(&mut self)
        -> Pin<Box<dyn Future<Output = Option<AudioFrame>> + Send + '_>>;
}
```

`AudioFrame` 只描述“编码后的 payload”：

```rust
pub struct AudioFrame {
    pub data: Vec<u8>,          // G.711 字节，或去掉 ADTS 头的 AAC raw frame
    pub samples: u32,           // 本帧对应的时间戳增量
    pub au_header: Option<Vec<u8>>, // AAC-hbr 的 AU header；G.711 为 None
}
```

`AudioTrackInfo` 描述整条轨：

```rust
pub struct AudioTrackInfo {
    pub codec: AudioCodec,
    pub payload_type: u8,
    pub clock_rate: u32,
    pub channels: u8,
    pub samples_per_frame: u32,
    pub fmtp: Option<Fmtp>,
}
```

`frame_duration()` 用 `samples_per_frame / clock_rate` 算发送节拍，用**纳秒精度**
（`Duration::from_nanos`），避免微秒截断：例如 AAC 的 1024/44100 = 23219.95us 若用
微秒会被截成 23219us，音频时钟长期快约 0.004%，与视频时间戳一起累积成漂移。

### 9.2 扩展名分派

`open_audio_source`：

| 扩展名 | 处理 |
|---|---|
| PS 文件头 | `PsAudioSource`，按 PSM 取 G.711/AAC |
| `.aac` / `.adts` | ADTS AAC |
| `.wav` | 流式解析 WAV，下混、按需重采样到 8k，再编码 |
| `.pcm` / `.raw` | 8kHz 单声道 16-bit little-endian PCM，按 A-law 编码 |
| `.alaw` / `.g711a` / `.pcma` | 已编码 A-law 字节 |
| `.ulaw` / `.g711u` / `.pcmu` | 已编码 µ-law 字节 |
| 无扩展名 | 看文件头：`RIFF....WAVE` 当 WAV，否则当 16-bit PCM |

### 9.3 G.711

`audio/g711.rs`：

- 固定 `SAMPLES_PER_FRAME = 160`，即 20ms @ 8kHz；
- 输入统一成 16-bit 线性 PCM；
- 输出 8-bit A-law 或 µ-law；
- 编码算法与 Sun `g711.c` 一致；
- 静音值：
  - A-law：`0xD5`
  - µ-law：`0xFF`

WAV 路径（全程流式）：

```text
WavStream::open
  → 扫描 RIFF chunk，只记录 fmt / data 的位置
  → read_mono：每次从 data 读最多 64 KiB
  → decode_samples（PCM 8/16/24/32、float32、A-law、µ-law）
  → downmix 到单声道
  → LinearResampler（采样率不是 8k 时）
  → encode_alaw / encode_ulaw
  → 按 160 样本切帧
```

细节：

- `WavStream` 打开时只读 chunk 头，`data` 前的 `LIST` 等块直接跳过；
- 每次读 64 KiB 对齐到帧边界，内存在常量级，不随文件增长；
- `downmix` 是对每个采样点求平均；
- `LinearResampler` 是带状态的线性插值，没有抗混叠滤波，跨块保持插值位置；
- WAV 的 format tag 是 6/7（A-law/µ-law）时，会先解码成 i16，再按原编码重新编码；
- 普通 PCM/float WAV 默认输出 A-law；
- 文件长度不是 160 的整数倍时，最后一帧用静音补齐；
- `infinite = true` 时播放到结尾会 `seek` 回 `data` 起点并重置重采样状态。

### 9.4 AAC

`audio/aac.rs` 处理 ADTS：

```text
ADTS frame:
  [7 字节头]  或 [9 字节头 + CRC]
  [raw AAC payload]
```

解析出的字段：

| 字段 | 用途 |
|---|---|
| `object_type` | ADTS profile + 1，AAC-LC 通常是 2 |
| `sample_rate_index` | 采样率索引 |
| `sample_rate` | RTP 时钟频率 |
| `channels` | SDP 的 encoding parameter |
| `frame_length` | 整个 ADTS 帧长度 |
| `header_len` | 7 或 9 |
| `samples` | `1024 * (blocks + 1)` |

`AacSource::open` 只读第一帧头，用它生成：

- `AudioTrackInfo`；
- `AudioSpecificConfig`（SDP `config=`）；
- `Fmtp::Aac`。

RTP 打包时去掉 ADTS 头，只发 raw AAC，并加 AU header：

```text
+------------------+------------------+------------------+
| AU-headers-length| AU-size(13)      | AU-Index(3)      |
| 2 bytes (=16)    | 2 bytes          | 包含在上 2 字节  |
+------------------+------------------+------------------+
| raw AAC data ...                                       |
+------------------+------------------+------------------+
```

例如 raw frame 100 字节：

```text
00 10 03 20
```

解释：

```text
00 10 = 16 bit，表示后面有 16 bit 的 AU header
03 20 = (100 << 3) | 0 = 0x0320
```

AAC 的 RTP 时间戳：

```text
每帧 += frame.samples
普通 AAC-LC：+1024
如果 ADTS 的 number_of_raw_data_blocks_in_frame > 0：+1024*(blocks+1)
```

发送节拍：

```text
frame_duration = samples_per_frame / clock_rate
```

常见值：

| 采样率 | 1024 样本的时长 |
|---|---|
| 8000 | 128ms |
| 16000 | 64ms |
| 44100 | 23.2ms |
| 48000 | 21.3ms |

### 9.5 音频 RTP 打包

`media/src/rtp/rtp_audio.rs`：

```rust
let frame = source.next_frame()?;
let max_data = RTP_MAX_PAYLOAD_SIZE.saturating_sub(au_header_len);

loop {
    // 每个 RTP 包都带 AU header（AAC）
    // payload = [AU header][fragment]
    // AAC: marker = 最后一片
    // G.711: marker = 第一个包
    // 同一 AU 内 timestamp 不变
    // 每片 sequence += 1
}

timestamp += frame.samples;
```

具体规则：

| 编码 | 每包内容 | marker |
|---|---|---|
| G.711 | 160 字节编码样本 | 只有整条流的第一个包为 1 |
| AAC | AU header + 最多 1396 字节 raw data | 每个 AU 的最后一片为 1 |

注意 G.711 的 marker：

代码里没有 VAD/talkspurt 检测，`first_packet` 在第一次发送后永久为 `false`。所以它并不是“每个静音段后的首包”，而是“整条流的首包”。

### 9.6 AAC 分片例子

假设一个 3000 字节的 AAC AU，44.1kHz：

```text
AU header = 00 10 5D C0   // (3000 << 3) = 0x5DC0

pkt0: seq=0 ts=0     payload=[00 10 5D C0][1396B] marker=0
pkt1: seq=1 ts=0     payload=[00 10 5D C0][1396B] marker=0
pkt2: seq=2 ts=0     payload=[00 10 5D C0][208B]  marker=1

下一帧: ts=1024
```

关键点：

- 三个包时间戳相同；
- 每个包都带 AU header；
- `AU-size` 填的是整个 AU 的大小，不是分片大小；
- marker 只在最后一个分片。

### 9.7 音频链路的已知限制

1. **AAC 假设是 ADTS AAC-LC**
   - 不解析 HE-AAC/SBR/PS；
   - `object_type` 直接来自 ADTS profile；
   - `AudioSpecificConfig` 只写基础字段；
   - 采样率/声道数以第一帧为准。

2. **`samples_per_frame` 只取第一帧**
   如果后续 ADTS 帧的 `number_of_raw_data_blocks_in_frame` 变化，RTP 时间戳会按每帧实际 `samples` 递增，但发送节拍仍按第一帧的 `samples_per_frame`，两者会不一致。

3. **ADTS 解析错误在循环模式下回卷，非循环模式直接停流**
   循环播放（`infinite = true`）时，`read_frame` 把「干净 EOF」和「尾部半帧/垃圾字节导致的读取或解析错误」都通过 `seek(0)` 回卷到文件头重读一次，跳过尾部脏数据继续循环；只有重读仍失败（如空文件）才返回 `None` 停流。非循环模式仍直接停流。

4. **WAV 重采样质量一般**
   线性插值适合语音，不适合音乐；44.1k/48k 素材会有混叠。

5. **音频循环与视频循环独立**
   两个文件都 `infinite = true`，各自回到开头；如果时长不同，内容会逐渐错位。

6. **循环点会重放源文件的前导静音**
   循环回卷到文件头（`seek(0)`）回到第 1 帧。如果源文件开头带前导静音（AAC 编码器
   priming、文件前导静音等），每次循环都会重放这段静音，表现为循环瞬间的
   「卡一下」（`test.aac` 前 9 帧 RMS≈1.4，约 209ms）。这不是丢帧或停流，而是
   源文件内容；属于正常现象，不做跳过处理。

7. **裸 PCM 格式固定**
   `.pcm`/`.raw` 固定按 8kHz、单声道、16-bit little-endian 解释，没有
   `--pcm-rate/--pcm-channels` 配置；采样率或声道数不匹配时会变速或产生噪声。

---

## 10. SDP 生成

`media/src/sdp.rs` 负责结构，`Session::generare_sdp` 负责填内容。

### 10.1 视频 + G.711 的典型 SDP

```text
v=0
o=- 1730000000 0 IN IP4 0.0.0.0
s=seminar
c=IN IP4 0.0.0.0
t=0 0
a=control:*
m=video 0 RTP/AVP 96
a=rtpmap:96 H265/90000
a=fmtp:96 profile-id=1; tier-flag=0; level-id=90; sprop-vps=...; sprop-sps=...; sprop-pps=...
a=control:track1
m=audio 0 RTP/AVP 8
a=rtpmap:8 PCMA/8000
a=control:track2
```

### 10.2 视频 + AAC 的音频段

```text
m=audio 0 RTP/AVP 97
a=rtpmap:97 MPEG4-GENERIC/44100/2
a=fmtp:97 streamtype=5; profile-level-id=1; mode=AAC-hbr; sizelength=13; indexlength=3; indexdeltalength=3; config=EhA=
a=control:track2
```

### 10.3 字段来源

| SDP 字段 | 来源 |
|---|---|
| `m=video ... 96` | 固定 payload type 96 |
| `m=audio ... 8/0/97` | `AudioCodec::payload_type()` |
| `a=rtpmap` 视频 | H.264/H.265 + 90000 |
| `a=rtpmap` 音频 | `AudioTrackInfo.encoding_name/clock_rate/channels` |
| `a=fmtp` H.264 | SPS/PPS base64、profile-level-id、packetization-mode=1 |
| `a=fmtp` H.265 | VPS/SPS/PPS base64、profile-id/tier-flag/level-id |
| `a=fmtp` AAC | streamtype/mode/sizelength/indexlength/config |
| `a=control` | 视频 `track1`，音频 `track2` |
| `c=` | 固定 `0.0.0.0` |
| `o=` | 当前 Unix 时间戳 + `0.0.0.0` |

### 10.4 已知问题

- `c=IN IP4 0.0.0.0` 和 `o=... IN IP4 0.0.0.0` 是写死的，部分客户端可能不接受，最好填实际监听 IP；
- `a=control:*` 是会话级控制，媒体级用 track1/track2，ffmpeg/ffplay 能处理；
- SDP 没有 `a=range:npt=0-`、`a=sendonly` 等可选属性，但不是必需。

---

## 11. TCP / UDP 发送路径

### 11.1 sink 输出裸 RTP 包

`RtpSink` 不再关心传输方式，只把 RTP 包交给 `RtpOutput`：

```rust
pub trait RtpOutput {
    fn write_packet(&mut self, packet: &[u8]) -> io::Result<()>;
}
```

两个实现：

- `InterleavedOutput`：TCP，加 `$ <channel> <len16>` 头；
- `PacketBuffer`：UDP，收集裸包（`data` + `spans`，不逐包分配）。

好处：

- UDP 不再先拼 `$` 帧再解析掉；
- sink 不需要 `set_channel`，channel 由发送端决定；
- TCP 仍只在发送前拼一次 interleaved 头。

### 11.2 TCP 路径

```rust
TrackTransport::Tcp { .. } => {
    for packet in packets.packets() {
        if packet.len() > RTP_MAX_PACKET_SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, ...));
        }
        let mut buf = Vec::with_capacity(packet.len() + 4);
        {
            let mut out = InterleavedOutput::new(channel, &mut buf);
            out.write_packet(packet)?;   // 拼一条完整的 $ 帧
        }
        writer.send(buf).await?;         // 一个 RTP 包 = 一条 channel 消息
    }
}
```

`buf` 始终只包含**一个 RTP 包**的 interleaved 帧：

- 视频 AU 有 N 个 RTP 包，就投递 N 次；
- AAC 分片同理，每个分片单独投递一次。

这样队列容量 256 对应的是 256 个包，而不是 256 个 AU；writer 仍对每条消息
调用一次 `write_all`，保证 `$` 帧不会被其它写者拆开。

反方向也要处理：客户端在 TCP 模式下会插播 `$` 帧（典型是 RTCP RR）。
读循环在解析请求前先用 `rtsp::connection::try_read_interleaved` 摘掉整帧：

```rust
async fn read_request(connection: &mut Connection<'_>) -> io::Result<Option<Vec<String>>> {
    let mut lines = Vec::new();
    loop {
        if let Some((channel, payload)) = try_read_interleaved(connection.reader()).await? {
            log::debug!("ignored inbound interleaved frame: channel={channel}");
            continue;                    // 帧被消费，继续读真正的请求
        }
        // ... read_line 解析请求头
    }
}
```

`try_read_interleaved` 用 `fill_buf()` 只探测第一个字节：不是 `$` 就返回
`None`，读指针不动，因此不会影响正常请求；是 `$` 就按 `$ <channel>
<len16> <payload>` 精确消费整帧。半帧 EOF 返回 `UnexpectedEof`，由上层断开
连接。目前只消费不解析（没有 RR 反馈），但不会再因为二进制字节被当成文本
而导致 UTF-8 解析失败或请求错位。

### 11.3 UDP 路径

```rust
TrackTransport::Udp { rtp_socket, client_rtp_port, .. } => {
    let peer = SocketAddr::new(peer_ip, *client_rtp_port);

    for packet in packets.packets() {
        rtp_socket.send_to(packet, peer).await?;
    }
}
```

关键点：

- UDP 目标 IP 是 RTSP TCP 连接的对端 IP；
- 目标端口是 `client_port`；
- 服务端源端口是 `server_port`；
- 每个 RTP 包单独 `send_to`，线上就是裸 RTP；
- RTCP socket 用于发送 SR/SDES/BYE（§12.5）；
- 两个 socket 都是 `tokio::net::UdpSocket`：`rtsp/src/transport.rs` 先用
  `std::net::UdpSocket` 绑定相邻端口并 `set_nonblocking(true)`，再
  `UdpSocket::from_std` 转成 async，`send_to` 是 `.await`，不会阻塞 worker。

### 11.4 为什么用 `RtpOutput`

`sink.handle_next` 是同步函数，而写端是 async 的。两者不能直接对接，所以：

- TCP：每个 RTP 包先拼成一条 `$` 帧收进 `Vec<u8>`，再单独投递 writer 任务；
- UDP：收进 `PacketBuffer`，发送端逐包 async `send_to`。

`RtpOutput` 把“包边界”和“传输 framing”分开，sink 只负责前者。

---

## 12. 时间戳与音视频同步

### 12.1 两条独立的时钟域

| 轨道 | RTP 时钟 | 每帧/包步进 | 发送节拍 |
|---|---|---|---|
| 视频 | 90000 | 分数累加 `clock_rate*den/num`（25.75fps → 3495/3496 交替） | `1 / frame_rate`（约 38.8ms） |
| G.711 | 8000 | 160 | 20ms |
| AAC | ADTS 采样率 | `1024 * (blocks+1)` | `samples / rate`（纳秒精度） |

音视频时间戳不共享数值，只共享 NPT 起点。

### 12.2 起点

- 视频 sink 初始 `timestamp = 0`、`seq = 0`；
- 音频 sink 初始 `timestamp = 0`、`seq = 0`；
- PLAY 响应 `RTP-Info` 写 `seq=0;rtptime=0`。

所以客户端会把两条流的 0 时刻对齐到 NPT 0。

### 12.3 一个时间轴例子

假设 25fps 视频 + G.711 音频：

```text
墙钟时间     视频 RTP ts     音频 RTP ts
0ms          0               0
20ms         -               160
40ms         3600            320
60ms         -               480
80ms         7200            640
```

到 1 秒：

```text
视频：90000
音频：8000
```

数值不同，但都表示 1 秒。

### 12.4 为什么音频不按视频帧步进

标准 RTP 的音频时间戳单位是音频采样率，不是视频帧号：

```text
音频 ts += 采样点数
```

如果强行按视频帧给音频 `+3600`，而 SDP 写的是 `PCMA/8000`，客户端会认为每个音频包是 450ms，声音会慢 11.25 倍。

可以“按视频帧长打包”（例如 40ms 一包，`+320`），但不能“按视频帧计数”。

### 12.5 RTCP SR/SDES（已实现）

`src/server.rs` 的 `run_rtcp` 每 5 秒给每个已 SETUP 的 track 发一次 compound RTCP：

```text
SR(ssrc, ntp_now, rtp_now, packet_count, octet_count)
SDES(CNAME="miniRtspServer")
```

- `rtp_now` 不是直接取“下一个包”的时间戳，而是用 `RtpStats::rtp_at(clock_rate, now)` 从**最近一次实际发包**外推：

  ```text
  rtp_now = last_rtp + (now - last_sent) * clock_rate
  ```

  这样 SR 里的 `(NTP, RTP)` 对应同一时刻，而不是相差一个帧间隔；
- sink 在每次实际发包时记录 `(Instant, rtp_ts)`；
- 超过 1 秒没发包（track 已停）时不再外推，直接返回 `last_rtp`；
- `packet_count` / `octet_count` 由 `RtpSink::stats()` 累计，octet 不含 RTP 头；
- 音视频共用同一个 CNAME，接收端据此判定它们来自同一端点；
- TCP 走 interleaved RTCP channel（视频 1、音频 3），UDP 走 `server_rtcp_port → client_rtcp_port`；
- TEARDOWN 时发 BYE。

接收端可用：

```text
wall_time(RTP) = NTP_sr + (RTP - RTP_sr) / clock_rate
```

把两条流映射到同一个墙钟。

### 12.6 仍然存在的同步限制

- 外推基于 `Instant`，与系统 NTP 时钟不是同一个时钟源；两者在采样瞬间有
  微秒级差异，可忽略。
- RTCP 与 RTP 共用 TCP 写锁，SR 到达时刻会有几毫秒抖动；实测视频
  `diff` 在 0–4ms（约 0–360 个 90kHz tick），音频在 0–1 个 tick。
- 不解析客户端发来的 RR，因此没有基于丢包的拥塞/码率反馈（TCP 模式下的
  入站 `$` 帧会被读循环完整消费，但内容只记 debug 日志，见 §11.2）。
- NTP 来自系统时钟，而不是播放起点，因此 PLAY 前后的 SR 无法精确表达
  “NPT 0 对应的墙钟”。
- PAUSE 期间不发 SR；恢复后 `last_sent` 会被新包刷新，不会把暂停时长算进去。
- 第一个 SR（约 5s）到达时，ffmpeg/ffplay 会把时间戳从「相对起点（首包 ts=0）」
  重锚到「NTP↔RTP 绝对映射」，两者相差 PLAY→首帧的延迟（约一个帧间隔），
  日志会打一条 `Non-monotonic DTS` 警告。这是一次性、无害的重锚，不影响出声；
  后续 SR 的抖动在毫秒级（见上文）。


### 12.7 发送节拍器必须固定在绝对网格

`run_track` / `run_rtcp` 的 `tokio::time::Interval` 统一用
`MissedTickBehavior::Burst`，**不能用 `Delay`**：

```text
Burst: deadline += period      → 迟到时立即补 tick，平均速率精确 = 1/period
Delay: deadline = now + period → 迟到的那段时间被永久丢弃
Skip:  deadline = now 之后的下一格 → 迟到超过一格就丢帧
```

`Delay` 在结构上等价于「发完一帧再 `sleep(period)`」，于是每帧的固定开销
（写锁竞争、`write_all`、runtime 调度延迟）都被加进周期：

```text
实际周期 = period + overhead
媒体时钟速率 = period / (period + overhead) < 1
```

而 RTP 时间戳仍按帧精确递增（`+samples` / `+clock_rate*den/num`），也就是**时间轴
本身没坏，坏的是供给速率**。它以约 `overhead/period` 的比例线性慢于墙钟：

```text
AAC 44100: period = 23.220ms，若 overhead ≈ 100µs → 慢约 0.43%
累积 90s ≈ 少发 0.39s 的媒体时间
```

播放端（ffplay 以音频为 master）的音频队列只有百毫秒级，赤字超过队列深度后
音频回调拿不到样本 → 欠载 → 静音，且因为供给永远追不上消费，**不会自行恢复**。
这就是「前两圈正常、第三圈开始没声」的成因；`-sync ext`（外部时钟）和 vlc
（不以音频为 master）都不会把这种缓慢性欠载放大成静音。

`Burst` 的代价：客户端长时间背压（不回读 TCP）后恢复时会连续补发一串 tick，
形成一次包突发；但时间戳连续、不丢帧，优于永久漂移。`Skip` 虽然也不累积漂移，
但迟到超过一个周期时是直接丢帧，媒体时间轴永久少一截，会以另一种方式重新
引入同样的落后。

### 12.8 时间戳回绕

RTP 时间戳是 u32，会回绕：

| 时钟 | 回绕周期 |
|---|---|
| 90000 | 约 13.25 小时 |
| 8000 | 约 149 小时 |
| 44100 | 约 27 小时 |

代码用 `wrapping_add`，行为符合 RTP 规范；客户端应按差值处理，不应假设时间戳单调递增。

---

## 13. 测试与端到端验证

### 13.1 单元测试分布

| 文件 | 测试内容 |
|---|---|
| `media/src/codec/au.rs` | AU 分组、多 slice、H.265 suffix SEI、IDR 参数集补齐 |
| `media/src/rtp/rtp_h264.rs` | 同 AU 时间戳、marker、FU-A 边界 |
| `media/src/rtp/rtp_h265.rs` | 参数集单包、FU 类型 49、marker |
| `media/src/rtp/rtp_audio.rs` | G.711 160 步进、AAC 分片与 AU header |
| `media/src/audio/g711.rs` | 静音/满幅编码、往返误差、Encoded/WAV/PCM 三种流式 backend、分块切帧与循环 |
| `media/src/audio/aac.rs` | ADTS 头、AudioSpecificConfig、AU header、分块读取与循环回卷 |
| `media/src/audio/wav.rs` | RIFF 流式定位、PCM/A-law/µ-law 分块解码、增量重采样 |
| `media/src/ps.rs` | PS 探测、PES 解析（含 length=0）、H.264/G.711、ADTS AAC、IMKH 私有头、无界 PES 边界、`0x2A` 帧率兜底 |
| `media/src/sdp.rs` | H.264 SDP 生成 |
| `rtsp/src/request.rs` | 方法/版本/请求解析 |
| `rtsp/src/response.rs` | 响应序列化 |
| `rtsp/src/transport.rs` | UDP/TCP/multicast/端口对 |
| `rtsp/src/connection.rs` | 入站 interleaved 帧消费、非 `$` 字节不被误读 |
| `rtsp/src/handler.rs` | RTP-Info URL 补全 |
| `rtsp/src/auth.rs` | Digest 头解析 |

### 13.2 已验证的端到端组合

之前的本地验证覆盖：

```text
UDP × H.264 × PCMA/PCMU/AAC     可解码
UDP × H.265 × PCMA/PCMU/AAC     可解码
TCP × H.264 × PCMA/PCMU/AAC     可解码
TCP × H.265 × PCMA/PCMU/AAC     可解码
44.1kHz WAV × TCP/UDP            可解码（增量重采样到 8k）
裸 PCM（8k/mono/s16le）× TCP/UDP 可解码
TCP + AAC 连续播放 10 秒         稳定
PS × H.264 × G.711 × TCP/UDP     可解码（脚本合成 PS，ffprobe/ffmpeg 验证）
只发视频                          正常
```

建议每次改 RTP/时间戳后重新跑一遍这个矩阵。

### 13.3 抓包与调试

```bash
# 看 RTSP 交互
sudo tcpdump -i any -n -A 'tcp port 5544'

# 看 UDP RTP
sudo tcpdump -i any -n 'udp and portrange 5000-6000'

# 看 RTP 时间戳/序列号
# Wireshark: rtp && rtp.timestamp
```

日志级别：

```bash
RUST_LOG=debug ./target/debug/miniRtspServer test.h265 test.aac
```

`server.rs` 会打印每个 RTSP 请求的原始行；`media` 会打印音频轨信息。

---

## 14. 已知限制与改进优先级

### P0：影响协议正确性

1. ~~**没有 RTCP SR/SDES**~~ **已解决**
   每个 track 每 5s 发 SR+SDES，TEARDOWN 发 BYE；TCP 走 interleaved、UDP 走
   `server_rtcp_port`。仍不解析客户端 RR（见 §12.6）。

2. ~~**PAUSE / ANNOUNCE 会 panic**~~ **已解决**
   PAUSE 已实现（停发可恢复）；ANNOUNCE 与未知方法返回 `501`，不再 `todo!()`。

3. ~~**认证失败不返回响应**~~ **已解决**
   认证失败统一回 `401`；未知 scheme、缺失 Digest 字段按失败处理，不再 panic。

4. ~~**TCP interleaved 入站数据未解析**~~ **已解决（消费但不解析）**
   读循环在解析请求前调用 `rtsp::connection::try_read_interleaved`，按
   `$ <channel> <len16> <payload>` 消费客户端插播的 RTCP RR 等帧；不是 `$`
   开头的字节原样留给 `read_line`。目前只丢弃并记 debug 日志，还没有 RR
   反馈逻辑（见 §12.6）。

5. ~~**Session 头不校验**~~ **已解决**
   `SETUP` 以外的请求校验 `Session`（分号前的 id），不匹配回 `454`。

6. **音视频起播点不一致**
   视频会跳到第一个 IDR，但时间戳重置为 0；音频从文件开头开始。
   如果 IDR 不在文件开头，视频会从源文件的较后位置开始，音频从文件开头开始；两者都声称从 NPT 0 开始，内容会错位。

### P1：影响播放质量/兼容性

7. **无 VUI 且无 PSM `0x2A` 时帧率回退 25fps**
   两者都没有 timing info 时，时间戳步进和发送节拍按 25fps 计算，可能与
   实际内容不符。

8. **不解析 PTS/DTS**
   含 B 帧的 H.264/H.265 文件时间戳会错。

9. **H.265 CRA 不作为起播点**
   只认 IDR；以 CRA 开头的文件可能找不到合法起点。

10. ~~**无 start code 文件会忙循环**~~ **已解决**
    `NaluIterator` 一次调用内最多回卷一次，整段数据都找不到 start code
    直接返回 `None`。

11. **AAC 只支持 ADTS AAC-LC**
    HE-AAC/SBR、非 ADTS、多 raw block 的节拍都有问题。

12. **SDP 写死 `0.0.0.0`**
    部分客户端可能拒绝或需要额外配置。

13. **RTP 序列号/时间戳/SSRC 不随机**
    固定从 0 开始、固定 SSRC，局域网够用，但不适合多客户端/公网。

14. **循环播放的时间戳不连续**
    文件回到开头时，RTP 时间戳继续递增，内容却跳回开头；客户端会看到内容跳跃但时间轴连续。（音频循环瞬间若听起来「卡一下」，通常是源文件前导静音被重放，见 §9.7 第 6 条，属正常现象。）

### P2：工程质量

15. ~~**文件 I/O 在 async task 中同步执行**~~ **已解决**
    视频用 `tokio::fs::File` 按块流式读取（`NaluIterator`/`AuIterator` 异步化），
    AAC、WAV、裸 PCM、已编码 G.711 同样按块读取并 `seek` 回起点循环；全程没有
    阻塞 `read`/`seek`，WAV/PCM 的解码、下混、重采样也改成增量状态机。

16. ~~**UDP `send_to` 是同步调用**~~ **已解决**
    RTP/RTCP socket 改为 `tokio::net::UdpSocket`，`send_to` 为 `.await`。

17. ~~**缺少配置**~~ **已解决**
    新增 `--port/--bind/--user/--password/--realm/--video/--audio/--timeout`
    及 `--help`，同时保留位置参数；凭据/realm 经 `AuthConfig` 注入。

18. ~~**缺少 session 超时/清理**~~ **已解决**
    每连接空闲超时（未播放时计时，播放中不计），超时 teardown 并断连；
    `Session: ...;timeout=` 与 `--timeout` 一致，且不再重复拼接。

19. ~~**缺少优雅关闭和错误恢复**~~ **已解决**
    Ctrl-C/SIGTERM 优雅关闭（广播 closed、发 BYE、退出）；
    `Session::new` 返回 `Result`，文件打不开只断当前连接；
    `Mutex` 中毒用 `into_inner` 恢复；writer 任务失败时发送方收到
    `BrokenPipe` 并停止，不再有写锁队头阻塞。

20. ~~**整文件读入内存**~~ **已解决**
    `NaluIterator`、`AacSource`、`WavStream`、裸 PCM、已编码 `G711Source`
    都按块读取，内存占用不再随文件大小增长；仅单块解码结果、重采样器窗口
    以及单条 NALU/AAC 帧需要临时缓冲（上限几十 KiB 量级）。

---

## 15. 建议的阅读顺序

如果第一次读这个项目，建议按“请求怎么进来 → 媒体怎么出去”的顺序：

### 第一步：入口和连接

1. `src/main.rs`
   - 命令行参数、日志、IP 获取、监听地址。
2. `src/server.rs`
   - `run`：accept、split、创建 Session、spawn 三个任务。
   - `handle_client`：读 RTSP 请求。
   - `run_track`：PLAY 后如何发送视频/音频。
   - `send_rtp`：TCP/UDP 分流。

### 第二步：RTSP 协议

3. `rtsp/src/connection.rs`
   - 读半端、写半端、Session 的关系。
4. `rtsp/src/request.rs`
5. `rtsp/src/router.rs`
   - 方法分发、认证。
6. `rtsp/src/handler.rs`
   - OPTIONS/DESCRIBE/SETUP/PLAY/TEARDOWN。
7. `rtsp/src/transport.rs`
   - Transport 解析、UDP 端口对。
8. `rtsp/src/response.rs`

### 第三步：媒体状态与 SDP

9. `media/src/session.rs`
   - Track、TrackTransport、sink、track_urls、watch。
10. `media/src/sdp.rs`
    - SDP 结构和序列化。

### 第四步：视频

11. `media/src/codec/parse.rs`
    - Annex-B NALU 读取。
12. `media/src/codec/au.rs`
    - NALU → AU，最关键的分组逻辑。
13. `media/src/rtp/rtp_packet.rs`
    - RTP 头和 interleaved 封装。
14. `media/src/rtp/rtp_h264.rs`
15. `media/src/rtp/rtp_h265.rs`

### 第五步：音频

16. `media/src/audio/source.rs`
    - 音频源抽象和扩展名分派。
17. `media/src/audio/g711.rs`
18. `media/src/audio/wav.rs`
19. `media/src/audio/aac.rs`
20. `media/src/rtp/rtp_audio.rs`

### 想改某个功能，看哪里

| 想改什么 | 先看 |
|---|---|
| 监听端口/地址 | `src/main.rs`、`src/server.rs` |
| 用户名/密码/realm | `rtsp/src/router.rs` |
| 新增 RTSP 方法 | `rtsp/src/request.rs`、`router.rs`、`handler.rs` |
| Transport 协商 | `rtsp/src/transport.rs`、`handler.rs` |
| SDP 内容 | `media/src/session.rs::generare_sdp`、`media/src/sdp.rs` |
| 视频帧率/时间戳 | `media/src/codec/sps.rs`、`media/src/session.rs`、`rtp_h264.rs`、`rtp_h265.rs` |
| AU 分组/参数集 | `media/src/codec/au.rs` |
| H.264 分片 | `media/src/rtp/rtp_h264.rs` |
| H.265 分片 | `media/src/rtp/rtp_h265.rs` |
| 音频格式支持 | `media/src/audio/source.rs` |
| G.711 编码 | `media/src/audio/g711.rs` |
| AAC 解析 | `media/src/audio/aac.rs` |
| 音频 RTP 打包 | `media/src/rtp/rtp_audio.rs` |
| TCP/UDP 发送 | `src/server.rs::send_rtp` |
| 音视频同步 | 需要新增 RTCP 模块，并改 `server.rs`、`session.rs` |

---

## 16. 关键数据结构速查

| 结构 | 文件 | 一句话 |
|---|---|---|
| `AccessUnit` | `codec/au.rs` | 一帧图像对应的 NAL 集合，带 IDR/IRAP 标记 |
| `AuIterator` | `codec/au.rs` | 把 NALU 流按图像边界分组，并缓存参数集 |
| `NaluIterator` | `codec/parse.rs` | 从 Annex-B 文件读 NALU |
| `RtpPacket` | `rtp/rtp_packet.rs` | RTP 头 + payload + interleaved 封装 |
| `RtpSink` | `rtp/rtp_packet.rs` | 一路媒体的 RTP 打包接口（视频/音频统一） |
| `RtpSinkH264/H265` | `rtp/rtp_h264.rs` / `rtp_h265.rs` | AU 源 + 单 NAL / FU 分片、marker、时间戳 |
| `AudioSource` | `audio/source.rs` | 音频帧源接口 |
| `AudioFrame` | `audio/source.rs` | 编码后 payload + 时间戳增量 + AU header |
| `AudioTrackInfo` | `audio/source.rs` | 编码、采样率、声道、payload type、fmtp |
| `RtpSinkAudio` | `rtp/rtp_audio.rs` | 音频帧源 + RTP，G.711 单包/AAC 分片 |
| `TrackTransport` | `session.rs` | TCP interleaved 或 UDP 端口对 |
| `Session` | `session.rs` | 连接内的所有媒体状态 |
| `SDP` / `MediaInfo` | `sdp.rs` | SDP 结构和序列化 |

---

## 17. 协议参考

- RTSP 1.0：RFC 2326
- RTP/RTCP：RFC 3550
- RTP Profile for Audio and Video：RFC 3551
- H.264 RTP：RFC 6184
- H.265 RTP：RFC 7798
- AAC RTP（AAC-hbr）：RFC 3640

理解代码时，最值得对照的三处：

1. **RFC 6184 的 FU-A 图** 对照 `rtp_h264.rs::send_nalu`；
2. **RFC 7798 的 FU 图** 对照 `rtp_h265.rs::send_nalu`；
3. **RFC 3640 的 AU header** 对照 `aac.rs::au_header` 和 `rtp_audio.rs`。

---

## 18. 一句话总结

这个项目的核心不是“RTSP 解析”，而是：

```text
把文件里的 Annex-B NALU 按图像分组（AU）
  → 每个 AU 共用一个 RTP 时间戳
  → 每个 NAL 按 MTU 做单包/FU 分片
  → marker 只打在 AU 最后一个包
  → 音频按采样数独立步进
  → 最后通过 TCP interleaved 或 UDP 发出去
```

把这几步串起来，再看 `Session` 和 `Transport` 如何保存协商结果，整个代码就通了。

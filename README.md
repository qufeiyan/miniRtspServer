# miniRtspServer

![license](https://img.shields.io/badge/license-MIT-orange)
![prs](https://img.shields.io/badge/PRs-welcome-brightgreen)
![poweredby](https://img.shields.io/badge/powered%20by-qufeiyan-red)

`miniRtspServer` 是一个使用 Rust 编写的轻量级 RTSP 服务器。它读取本地
H.264/H.265 视频和音频文件（含 MPEG-PS 封装），通过 RTP/RTCP 推送给 RTSP
客户端，适合局域网调试、嵌入式演示和流媒体协议学习。

## 特性

- **视频**：H.264/H.265，Annex-B 流式解析，支持单 NAL 与 FU-A/FU 分片。
- **音频**：G.711 A-law/µ-law；AAC（ADTS 输入、AAC-hbr 打包）。WAV、裸 PCM
  会增量解码并转成 G.711。
- **容器**：裸 Annex-B / ADTS / WAV 等文件，或 MPEG-PS（`.ps`）。PS 按 PSM
  自动识别 H.264/H.265 与 G.711/AAC，内嵌音频随视频一起推流；SPS 没有 VUI
  timing info 时用 PSM `0x2A` 描述符兜底帧率。
- **传输**：TCP interleaved RTP/RTCP，或 UDP RTP + RTCP。
- **控制**：OPTIONS / DESCRIBE / SETUP / PLAY / PAUSE / TEARDOWN，Basic 与
  Digest 认证，Session 校验与空闲超时。
- **流式 I/O**：媒体文件按块读取，内存不随文件大小增长；支持循环播放。
- **可运维**：`--user/--password/--realm/--port/--bind/--timeout` 等命令行
  参数，Ctrl-C / SIGTERM 优雅关闭并发送 RTCP BYE。

## 安装

### 预编译二进制

从 [Releases](https://github.com/qufeiyan/miniRtspServer/releases) 下载对应平台的压缩包。
发布工作流会构建下表中的全部目标，具体资产以对应 Release 页面为准：

| 平台 | 目标三元组 | 格式 |
| --- | --- | --- |
| Linux x86_64 | `x86_64-unknown-linux-musl` | `.tar.gz` |
| Linux aarch64 | `aarch64-unknown-linux-musl` | `.tar.gz` |
| Linux armv7 | `armv7-unknown-linux-musleabihf` | `.tar.gz` |
| macOS Intel | `x86_64-apple-darwin` | `.tar.gz` |
| macOS Apple Silicon | `aarch64-apple-darwin` | `.tar.gz` |
| Windows x86_64 | `x86_64-pc-windows-msvc` | `.zip` |

压缩包内是单个 `miniRtspServer` 可执行文件（Windows 为 `.exe`）。Linux 产物使用
musl 静态链接，可直接拷贝到任意发行版运行，无需安装 Rust 或额外系统库。

### 从源码构建

确保已安装 Rust 开发环境，然后：

```bash
git clone https://github.com/qufeiyan/miniRtspServer.git
cd miniRtspServer
cargo build --release --workspace
```

## 使用方法

```text
miniRtspServer [video_file] [audio_file] [options]

位置参数: video_file 同 --video，audio_file 同 --audio

  -p, --port <port>        监听端口（默认 5544）
  -b, --bind <ip>          监听地址（默认用默认路由探测）
  -u, --user <name>        认证用户名（默认 admin）
  -P, --password <secret>  认证密码（默认 123456）
  -r, --realm <realm>      Digest realm（默认 "rust rtsp-server"）
  -i, --video <path>       视频文件: H.264/H.265 裸流或 MPEG-PS
  -a, --audio <path>       音频文件: AAC(ADTS)/WAV/PCM/G.711；PS 内嵌音频可省略
  -t, --timeout <secs>     会话空闲超时（默认 60）
  -v, --verbose            输出全量日志（默认仅 RTSP 协议请求与 error）
  -V, --version            显示版本
  -h, --help               显示帮助
```

打印控制：仅按日志级别控制。默认 `info` 级别只输出 RTSP 协议请求行与 `error` 日志，
其余 `info`/`warn` 打印统一降到 `debug` 默认静默；`--verbose` 时输出全量 `debug` 日志。
`RUST_LOG` 可覆盖默认过滤。

示例：

```bash
# 位置参数：视频 + 音频
./target/release/miniRtspServer test.h265 test.aac --bind 0.0.0.0 --port 5544

# 也可以只用命名参数
./target/release/miniRtspServer \
    --video test.h264 --audio test.wav \
    --user admin --password 123456 \
    --bind 127.0.0.1 --port 8554

# PS 文件：内嵌音视频自动解复用，不需要 --audio
./target/release/miniRtspServer --video test.ps --bind 127.0.0.1 --port 8554

# TCP / UDP 播放
ffplay -rtsp_transport tcp "rtsp://admin:123456@127.0.0.1:5544/live"
ffplay -rtsp_transport udp "rtsp://admin:123456@127.0.0.1:5544/live"
```

说明：

- 不传视频路径时默认使用 `$HOME/coder/rust/miniRtspServer/test.h265`（home
  目录下的绝对路径，不是当前目录）。
- 不传 `--bind` 时通过 UDP `connect("8.8.8.8:80")` 探测本机出口 IP；离线或
  容器环境请显式使用 `--bind 0.0.0.0`。
- `.pcm`/`.raw` 固定按 8kHz、单声道、16-bit little-endian 解释，其他采样率
  会变速，需要先自行转换。
- 支持的音频扩展名：`.aac`/`.adts`、`.wav`、`.pcm`/`.raw`、`.alaw`/
  `.g711a`/`.pcma`、`.ulaw`/`.g711u`/`.pcmu`；无扩展名时按文件头判断
  WAV 或 16-bit PCM。
- 容器按文件头识别，不依赖扩展名：前 64KB 内出现 PS pack header
  （`00 00 01 BA`，允许前面有私有头）时按 MPEG-PS 解复用。PS 内的音频
  默认自动挂载；显式传 `--audio` 时以显式文件为准。没有 PSM 的 PS 音频按
  G.711 A-law 处理。
- PS 帧率优先级：SPS VUI → PSM `0x2A`（AVC timing and HRD）的
  `num_units_in_tick` → 默认 25fps。`0x2A` 是标准描述符，海康写入的末尾
  宽高字节属于厂商扩展，解析时忽略。

## 集成到其他项目

当前 crate 只有二进制 target，没有 lib target，因此不存在
`miniRtspServer::start_server()` 这样的库 API。推荐把它作为独立进程启动，
客户端通过 RTSP 地址接入；如果需要在 Rust 进程内嵌，需要先新增 lib target
并自行封装启动/停止接口。

## 测试

```bash
cargo test --workspace
```

当前基线：`media` 79 个测试、`rtsp` 23 个测试，根包 0 个（入口与 accept
循环靠端到端验证）。

更详细的实现解析见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)，Tokio
用法教程见 [docs/tokio-guide.html](docs/tokio-guide.html)。

## 贡献

我们欢迎社区的贡献！如果你发现了 bug、有新的功能建议或者想要改进文档，请遵循以下步骤：

1. **Fork 仓库**：点击项目页面上的 `Fork` 按钮，将项目复制到你的 GitHub 账户下。
2. **创建新分支**：在你的本地仓库中创建一个新的分支来进行修改。
```bash
git checkout -b my-feature-branch
```
3. **提交修改**：只添加本次改动的文件并提交，仓库根目录常残留本地测试流
   （`*.h264`、`*.h265`、`*.ps` 等），不要用 `git add .`。提交信息沿用
   `feat:`/`fix:`/`doc:`/`ci:` 等前缀，描述中英文均可；提交前先运行
   `cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`。
```bash
git add src/ media/src/ rtsp/src/ README.md
git commit -m "feat: 描述你的修改"
```
4. **推送分支**：将你的分支推送到你的 GitHub 仓库。
```bash
git push origin my-feature-branch
```
5. **创建 Pull Request**：在 GitHub 上创建一个 Pull Request，描述你的修改内容和目的。

## 许可证

本项目采用 [MIT 许可证](LICENSE) 进行许可。

## 联系我们

如果你有任何问题或建议，可以通过以下方式联系我们：

- **GitHub Issues**：在项目的 [Issues 页面](https://github.com/qufeiyan/miniRtspServer/issues) 提交问题。
- **Email**：[2491411913@qq.com](mailto:2491411913@qq.com)

感谢你的关注和支持！

## 参考

- [Real Time Streaming Protocol (RTSP)(rfc2326)](https://www.rfc-editor.org/rfc/rfc2326)
- [RTP: A Transport Protocol for Real-Time Applications (RFC 3550)](https://www.rfc-editor.org/rfc/rfc3550)
- [RTP Payload Format for H.264 Video (RFC 6184)](https://www.rfc-editor.org/rfc/rfc6184)

# AGENTS.md

## Structure: one Cargo workspace with 3 packages

- Root package `miniRtspServer` (binary) at `src/` — entrypoint `src/main.rs` → `src/server.rs` (`Server::run`). It is also the workspace root: root `Cargo.toml` has `[workspace]` with `members = ["media", "rtsp"]` and `default-members = [".", "media", "rtsp"]`.
- `rtsp/` — RTSP protocol: `request`/`response` parsing, `router` → `handler` dispatch, `auth` (basic+digest, `AuthConfig`), `connection` (reader + `WriterHandle` writer task).
- `media/` — H.264/H.265 bitstream parsing (`codec/`), MPEG-PS demux (`ps.rs`), RTP packetization (`rtp/`), SDP generation, `session`.
- Root depends on both via path deps.

Flow: `main.rs` parses args, binds `<bind-ip>:<port>` → per-connection `rtsp::router::Router::route` dispatches to a handler → `media::session::Session` feeds NALUs through `RtpSinkH264/H265`, framed by a single writer task (TCP interleaved) or `tokio::net::UdpSocket`. PS input is demuxed by `media::ps::{PsVideoSource,PsAudioSource}` into the same sinks.

## Commands

- Build / test what CI runs: `cargo build --workspace --locked`, `cargo test --workspace --locked` (from repo root; covers all three packages).
- Per package: `cargo test -p media`, `cargo test -p rtsp`.
- Focused test: `cargo test -p rtsp <name>`.
- Clippy: `cargo clippy --workspace --all-targets --locked -- -D warnings`.
- No custom clippy/rustfmt config; the tree is rustfmt-clean. CI enforces `cargo fmt --all -- --check` and clippy with `-D warnings`; keep repo-wide formatting in its own commit and list it in `.git-blame-ignore-revs`.

## Test state

- `cargo test --workspace`: `media` 79 pass, `rtsp` 23 pass, root 0 tests (entrypoint covered by end-to-end runs).
- Verify end-to-end with `ffprobe`/`ffplay` over both `-rtsp_transport tcp` and `udp`.

## Runtime options (`src/main.rs`)

```text
miniRtspServer [video_file] [audio_file]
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
```

- 打印控制：仅按日志级别控制。默认 `info` 级别：RTSP 协议请求行（方法 + URL）与所有 `error` 日志输出；其余 `info`/`warn` 打印统一降到 `debug`，默认静默。`--verbose` 输出全量 `debug` 日志。未传 `--verbose` 时 `RUST_LOG` 可覆盖默认过滤。
- Without `--bind`, the local IP is discovered via UDP connect to `8.8.8.8:80`; the server exits with "get local ip failed" without outbound network. Use `--bind 0.0.0.0` offline.
- Default video path is `$HOME/coder/rust/miniRtspServer/test.h265` (home-relative, not cwd). Sample streams (`test.h264`, `test.h265`, `testb.h265`) are in the repo root; other `*.h264`/`*.slice` files in the root are untracked scratch data.
- Video/AAC/WAV/PCM/encoded G.711 files are streamed via `tokio::fs::File` in bounded blocks. Session creation scans video parameter sets and the audio header/first frame (to build SDP); the rest is read incrementally. WAV/PCM decode, downmix and resample incrementally. Playback loops by `seek` back to the start (`data` chunk for WAV).
- Containers are detected by file header, not extension: a file whose leading bytes contain a PS pack header (`00 00 01 BA`, possibly after a private prefix such as `IMKH`) goes through `media::ps`. Detection scans the first 64 KB for `00 00 01 BA` rather than trusting the very first start code, because a private prefix may itself contain `00 00 01` bytes. PSM `stream_type` selects H.264 (`0x1B`) / H.265 (`0x24`) and G.711 A/µ (`0x90/0x91`) / ADTS AAC (`0x0F`). PS embedded audio is attached automatically; explicit `--audio` wins. Without PSM, audio is ADTS if a syncword is found, else G.711 A-law. Video PES with `length=0` ends at the next `00 00 01` followed by a byte `>= 0xB9`. PSM descriptor `0x2A` (standard AVC timing and HRD) provides `num_units_in_tick` as a frame-rate fallback when the SPS has no VUI timing info; the trailing Hikvision-specific bytes in that descriptor are ignored.
- Both TCP interleaved and UDP RTP/RTCP paths exist. `Setup` parses the client's `Transport` and replies with a normalized header (same mode/ports plus `;ssrc=...`); for UDP it binds an adjacent RTP/RTCP port pair with tokio sockets.
- Still hard-coded: SSRCs (`VIDEO_SSRC`/`AUDIO_SSRC` in `media/src/session.rs`) and SDP `0.0.0.0`. RTP-Info now uses the track URL from SETUP instead of a fixed address.
- Idle timeout applies only when not playing (a playing client sends no RTSP requests); `Session` ids are validated (`454` on mismatch).
- Ctrl-C / SIGTERM triggers graceful shutdown (broadcast `closed`, RTCP BYE, then exit).

## CI / branches

- `.github/workflows/rust.yml`: on pushes/PRs to `master`, runs build/test with `--locked`, clippy (`-D warnings`) and `cargo fmt --all -- --check`. Trunk-based: short-lived branches go through PRs to `master`; there is no `dev` branch.
- `.github/workflows/release.yml`: on `v*` tags → builds Linux musl (`x86_64`/`aarch64`/`armv7`), macOS (`x86_64`/`aarch64`) and Windows `x86_64` binaries, uploads `miniRtspServer-<target>.tar.gz` (`.zip` on Windows) assets; `workflow_dispatch` only builds artifacts, does not create a Release. Linux targets are compiled with cross v0.2.5; the other targets build natively.

## Conventions

- Commit messages use conventional prefixes (`feat:`/`fix:`/`ci:`/`doc:`/`style:`/`chore:`) with Chinese or English descriptions; code comments are Chinese.
- The crate is binary-only (no lib target): there is no `miniRtspServer::start_server()` API. README and `docs/ARCHITECTURE.md` both document this; integrate by launching it as a separate process.

# AGENTS.md

## Structure: 3 separate Cargo packages, NOT a workspace

- Root package `miniRtspServer` (binary) at `src/` — entrypoint `src/main.rs` → `src/server.rs` (`Server::run`).
- `rtsp/` — RTSP protocol: `request`/`response` parsing, `router` → `handler` dispatch, `auth` (basic+digest), `connection`.
- `media/` — H.264/H.265 bitstream parsing (`codec/`), RTP packetization (`rtp/`), SDP generation, `session`.
- Root depends on both via path deps; there is **no `[workspace]` table**, so root-level cargo commands only cover the root package (sub-crates are compiled as dependencies but their tests/formatting are not run).

Flow: `main.rs` binds `<LAN-IP>:5544` → per-connection `rtsp::router::Router::route` dispatches to a handler → `media::session::Session` feeds NALUs through `RtpSinkH264/H265`, written to the client's TCP stream.

## Commands

- Build / test what CI runs: `cargo build`, `cargo test` (from repo root).
- **The real unit tests only run from inside the sub-crates**: `cd rtsp && cargo test`, `cd media && cargo test`. There is no way to run them via `-p` from the root (not a workspace).
- Focused test: `cd rtsp && cargo test <name>`.
- No clippy/rustfmt config and no fmt/clippy CI step; `cargo fmt` at root only formats `src/`, not `rtsp/`/`media/`.

## Test state (verified at clean HEAD `0e4e51c`)

- Root `cargo test` runs **0 tests** — CI's "Run tests" step is effectively a no-op.
- `cd media && cargo test` **fails to compile**: the test module in `media/src/sdp.rs` imports `crate::session::MediaInfo`, which is private.
- `cd rtsp && cargo test`: 6 pass, `auth::tests::test_parse_digest_header` **fails**.
- These failures pre-date your change — run `cargo check` first to establish a baseline before assuming you broke the build (the `dev` branch carries uncommitted, sometimes non-compiling, work).

## Runtime gotchas (`src/main.rs`)

- Listens on `<LAN-IP>:5544`; local IP is discovered via UDP connect to `8.8.8.8:80` — the server exits with "get local ip failed" without outbound network.
- Video source is hard-coded to `$HOME/coder/rust/miniRtspServer/test.h265` (home-relative, not cwd). Sample streams (`test.h264`, `test.h265`, `testb.h265`) are in the repo root; other `*.h264`/`*.slice` files in the root are untracked scratch data.
- RTP is written directly to the RTSP TCP connection; **no UDP RTP path exists**. `Setup` just echoes the client's `Transport` header back (plus `;ssrc=12345678`).
- Hard-coded values: credentials `admin`/`123456` and digest realm `"rust rtsp-server"` in `rtsp/src/router.rs`; RTP-Info URL `192.168.3.27:5544` in `rtsp/src/handler.rs` (`PlayHandler`).
- `Router::route` contains `todo!()` panics for `Pause`/`Announce`/`Uninitialized` methods and for a missing/unknown `Authorization` header — these crash the server, not return an error.

## CI / branches

- `.github/workflows/rust.yml`: build + test only, triggers **only on `master`**. Development happens on `dev`, which gets no CI until a PR targets `master`.
- `.github/workflows/release.yml`: on `v*` tags → builds `x86_64-unknown-linux-musl` static binary and uploads it as the release asset.

## Conventions

- Commit messages use conventional prefixes (`feat:`/`fix:`/`ci:`/`doc:`/`style:`/`chore:`) with Chinese descriptions; code comments are Chinese.
- The README is partly aspirational: the "集成到其他项目" example (`miniRtspServer::start_server()`) does not exist — the crate is binary-only with no lib target.

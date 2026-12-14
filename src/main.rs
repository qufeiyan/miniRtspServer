// #![feature(write_all_vectored)]
use std::io::Write;
use std::{
    net::{IpAddr, UdpSocket},
    sync::Arc,
    time::Duration,
};

use rtsp::auth::AuthConfig;

mod server;
use server::{Server, ServerConfig};

/// 启动配置。默认值可用命令行参数覆盖：
///
/// ```text
/// miniRtspServer [video_file] [audio_file]
///   -p, --port <port>        监听端口（默认 5544）
///   -b, --bind <ip>          监听地址（默认用默认路由探测）
///   -u, --user <name>        认证用户名（默认 admin）
///   -P, --password <secret>  认证密码（默认 123456）
///   -r, --realm <realm>      Digest realm
///   -i, --video <path>       视频文件: H.264/H.265 裸流或 MPEG-PS
///   -a, --audio <path>       音频文件: AAC(ADTS)/WAV/PCM/G.711；PS 内嵌音频可省略
///   -t, --timeout <secs>     会话空闲超时（默认 60）
///   -v, --verbose            输出全量日志（默认仅 RTSP 协议请求与 error）
///   -V, --version            显示版本
/// ```
struct Config {
    bind: Option<IpAddr>,
    port: u16,
    user: String,
    password: String,
    realm: String,
    video: String,
    audio: Option<String>,
    timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        Config {
            bind: None,
            port: 5544,
            user: "admin".to_string(),
            password: "123456".to_string(),
            realm: "rust rtsp-server".to_string(),
            video: format!("{}/coder/rust/miniRtspServer/test.h265", home),
            audio: None,
            timeout: Duration::from_secs(60),
        }
    }
}

fn print_usage() {
    eprintln!(concat!(
        "用法: miniRtspServer [video_file] [audio_file]\n",
        "\n",
        "位置参数: video_file 同 --video，audio_file 同 --audio\n",
        "\n",
        "选项:\n",
        "  -p, --port <port>        监听端口 (默认 5544)\n",
        "  -b, --bind <ip>          监听地址 (默认自动探测)\n",
        "  -u, --user <name>        认证用户名 (默认 admin)\n",
        "  -P, --password <secret>  认证密码 (默认 123456)\n",
        "  -r, --realm <realm>      Digest realm (默认 rust rtsp-server)\n",
        "  -i, --video <path>       视频文件: H.264/H.265 裸流或 MPEG-PS\n",
        "  -a, --audio <path>       音频文件: AAC(ADTS)/WAV/PCM/G.711；PS 内嵌音频可省略\n",
        "  -t, --timeout <secs>     会话空闲超时秒数 (默认 60)\n",
        "  -v, --verbose            输出全量日志 (默认仅 RTSP 协议请求与 error)\n",
        "  -V, --version            显示版本\n",
        "  -h, --help               显示帮助\n",
        "\n",
        "格式按文件头自动识别，不依赖扩展名。--video 为 MPEG-PS 时自动附带内嵌音视频，\n",
        "显式 --audio 优先。\n"
    ));
}

fn parse_args() -> Result<Config, String> {
    let mut config = Config::default();
    let mut positional = Vec::new();
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} 需要一个值"));
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            "-p" | "--port" => {
                let v = value("--port")?;
                config.port = v.parse().map_err(|_| format!("非法端口: {v}"))?;
            }
            "-b" | "--bind" => {
                let v = value("--bind")?;
                config.bind = Some(v.parse().map_err(|_| format!("非法监听地址: {v}"))?);
            }
            "-u" | "--user" => config.user = value("--user")?,
            "-P" | "--password" => config.password = value("--password")?,
            "-r" | "--realm" => config.realm = value("--realm")?,
            "-i" | "--video" => config.video = value("--video")?,
            "-a" | "--audio" => config.audio = Some(value("--audio")?),
            "-t" | "--timeout" => {
                let v = value("--timeout")?;
                let secs = v.parse().map_err(|_| format!("非法超时: {v}"))?;
                config.timeout = Duration::from_secs(secs);
            }
            "-V" | "--version" => {
                println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            // --verbose 只影响日志过滤，已在 main 初始化 logger 前单独扫描，这里仅识别。
            "-v" | "--verbose" => {}
            other if other.starts_with('-') => return Err(format!("未知选项: {other}")),
            // 向后兼容：第一个位置参数是视频，第二个是音频。
            other => positional.push(other.to_string()),
        }
    }

    if let Some(video) = positional.first() {
        config.video = video.clone();
    }
    if let Some(audio) = positional.get(1) {
        config.audio = Some(audio.clone());
    }
    Ok(config)
}

/// 通过 UDP connect 探测默认路由的本地地址；失败返回 None。
fn get_local_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    socket.local_addr().ok().map(|addr| addr.ip())
}

/// 等待 Ctrl-C 或 SIGTERM，用于优雅关闭。
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    log::debug!("shutdown signal received");
}

#[tokio::main]
async fn main() {
    // --verbose 只控制日志级别，需在初始化 logger 前单独扫描；之后再完整解析参数，
    // 这样非法参数也能通过 log::error! 正常输出。
    let verbose = std::env::args()
        .skip(1)
        .any(|arg| arg == "--verbose" || arg == "-v");
    // 打印控制：默认 info 级别，只保留 RTSP 协议请求行与 error 日志；其余打印
    // 统一降到 debug，--verbose 时输出全量。未传 --verbose 时 RUST_LOG 可覆盖默认。
    let mut builder = if verbose {
        let mut builder = env_logger::Builder::new();
        builder.filter_level(log::LevelFilter::Debug);
        builder
    } else {
        env_logger::Builder::from_env(
            env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info"),
        )
    };
    builder
        .format(|buf, record| {
            // use std::io::Write;
            use chrono::Local;
            use env_logger::fmt::style::{Style, AnsiColor};
            let subtle = Style::new()
                .fg_color(Some(AnsiColor::BrightBlack.into()));
            let level_style = buf.default_level_style(record.level());
            writeln!(
                buf,
                "{subtle}[{subtle:#}{} {level_style}{:<5}{level_style:#} {}:{}:{}{subtle}]{subtle:#} {}",
                Local::now().format("%Y-%m-%d %H:%M:%S%Z"),
                record.level(),
                record.module_path().unwrap_or("<unnamed>"),
                record.file().unwrap_or("<unnamed>"),
                record.line().unwrap_or(0),
                record.args()
            )
        })
        .init();

    let config = match parse_args() {
        Ok(config) => config,
        Err(error) => {
            log::error!("{}", error);
            print_usage();
            std::process::exit(2);
        }
    };

    let bind = match config.bind.or_else(get_local_ip) {
        Some(ip) => ip,
        None => {
            log::error!("get local ip failed");
            std::process::exit(1);
        }
    };
    let socket_addr = format!("{}:{}", bind, config.port);

    let server = Server::new(ServerConfig {
        socket_addr: socket_addr.clone(),
        video_file: Arc::new(config.video),
        audio_file: config.audio.map(Arc::new),
        auth: Arc::new(AuthConfig::new(config.user, config.password, config.realm)),
        session_timeout: config.timeout,
    });

    log::debug!("Listening on {}", socket_addr);
    server.run(shutdown_signal()).await;
    log::debug!("hi, server shutdown.");
}

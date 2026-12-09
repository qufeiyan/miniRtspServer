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
///   --port <port>         监听端口（默认 5544）
///   --bind <ip>           监听地址（默认用默认路由探测）
///   --user <name>         认证用户名（默认 admin）
///   --password <secret>   认证密码（默认 123456）
///   --realm <realm>       Digest realm
///   --video <path>        视频文件
///   --audio <path>        音频文件
///   --timeout <secs>      会话空闲超时（默认 60）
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
    eprintln!(
        "用法: miniRtspServer [video_file] [audio_file]\n\
         \n\
         选项:\n\
           --port <port>        监听端口 (默认 5544)\n\
           --bind <ip>          监听地址 (默认自动探测)\n\
           --user <name>        认证用户名 (默认 admin)\n\
           --password <secret>  认证密码 (默认 123456)\n\
           --realm <realm>      Digest realm (默认 rust rtsp-server)\n\
           --video <path>       视频文件\n\
           --audio <path>       音频文件\n\
           --timeout <secs>     会话空闲超时秒数 (默认 60)\n\
           -h, --help           显示帮助"
    );
}

fn parse_args() -> Result<Config, String> {
    let mut config = Config::default();
    let mut positional = Vec::new();
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .ok_or_else(|| format!("{name} 需要一个值"))
        };
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            "--port" => {
                let v = value("--port")?;
                config.port = v.parse().map_err(|_| format!("非法端口: {v}"))?;
            }
            "--bind" => {
                let v = value("--bind")?;
                config.bind = Some(v.parse().map_err(|_| format!("非法监听地址: {v}"))?);
            }
            "--user" => config.user = value("--user")?,
            "--password" => config.password = value("--password")?,
            "--realm" => config.realm = value("--realm")?,
            "--video" => config.video = value("--video")?,
            "--audio" => config.audio = Some(value("--audio")?),
            "--timeout" => {
                let v = value("--timeout")?;
                let secs = v.parse().map_err(|_| format!("非法超时: {v}"))?;
                config.timeout = Duration::from_secs(secs);
            }
            other if other.starts_with("--") => return Err(format!("未知选项: {other}")),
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
    log::info!("shutdown signal received");
}

#[tokio::main]
async fn main() {
    let env = env_logger::Env::default().filter_or(env_logger::DEFAULT_FILTER_ENV, "info");
    let mut builder = env_logger::Builder::from_env(env);
    builder.format(|buf, record| {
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
        auth: Arc::new(AuthConfig::new(
            config.user,
            config.password,
            config.realm,
        )),
        session_timeout: config.timeout,
    });

    log::info!("Listening on {}", socket_addr);
    server.run(shutdown_signal()).await;
    log::info!("hi, server shutdown.");
}

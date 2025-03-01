#![feature(write_all_vectored)]
use std::io::Write;
use std::{net::{IpAddr, UdpSocket}, sync::Arc};
mod server;
use server::Server;

fn main() {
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
    let get_local_ip = || -> Option<IpAddr> {
        let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("8.8.8.8:80").ok()?;
        let local_addr = socket.local_addr().ok()?;
        Some(local_addr.ip())
    };
    match get_local_ip() {
        Some(ip) => {
            let ip_with_port = format!("{}:5544", ip);
            let home_dir = std::env::var("HOME").expect("HOME not set");
            let relative_path = "coder/rust/miniRtspServer/test.h265";
            let stream_file = format!("{}/{}", home_dir, relative_path);
            let video_file = Arc::new(stream_file);
            let server = Server::new(&ip_with_port, video_file);
            log::info!("Listening on {}", ip_with_port);
            server.run();
        }
        None => {
            log::error!("get local ip failed");
        }
    }
    log::info!("hi, server shutdown.");
}
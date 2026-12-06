use std::sync::{Arc, Mutex};
use tokio::io::BufReader;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::Mutex as AsyncMutex;
use media::session::Session;

pub struct Connection<'a> {
    reader: BufReader<OwnedReadHalf>,
    writer: Arc<AsyncMutex<OwnedWriteHalf>>,
    pub session: Arc<Mutex<Session<'a>>>,
}

impl<'a> Connection<'a> {
    pub fn new(
        reader: OwnedReadHalf,
        writer: Arc<AsyncMutex<OwnedWriteHalf>>,
        session: Arc<Mutex<Session<'a>>>,
    ) -> Self {
        Connection {
            reader: BufReader::new(reader),
            writer,
            session,
        }
    }

    pub fn reader(&mut self) -> &mut BufReader<OwnedReadHalf> {
        &mut self.reader
    }

    /// RTSP 响应和 RTP 数据共享同一个写端, 由互斥锁保证写入不交错
    pub fn writer(&self) -> Arc<AsyncMutex<OwnedWriteHalf>> {
        Arc::clone(&self.writer)
    }

    pub fn get_session(&self) -> Arc<Mutex<Session<'a>>> {
        Arc::clone(&self.session)
    }
}

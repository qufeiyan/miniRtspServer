use std::io;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::mpsc;

use media::session::Session;

use crate::auth::AuthConfig;

/// RTSP TCP interleaved 帧的起始字节（RFC 2326 §10.12）。
pub const INTERLEAVED_MAGIC: u8 = b'$';

/// 尝试从读端读出一个 interleaved 帧：`$ <channel> <len16> <payload>`。
///
/// - `Ok(None)`：下一个字节不是 `$`，读指针不动，调用方继续按文本解析；
/// - `Ok(Some((channel, payload)))`：整帧已被消费；
/// - 半帧 EOF 返回 `UnexpectedEof`，由调用方结束连接。
///
/// 客户端在 TCP 模式下会用这个格式插播 RTCP RR，读循环必须先摘掉它，
/// 否则二进制字节会被当成 RTSP 文本，导致 UTF-8 解析失败并断开连接。
pub async fn try_read_interleaved<R>(reader: &mut R) -> io::Result<Option<(u8, Vec<u8>)>>
where
    R: AsyncBufRead + Unpin,
{
    {
        let head = reader.fill_buf().await?;
        if head.first() != Some(&INTERLEAVED_MAGIC) {
            return Ok(None);
        }
    }

    let mut header = [0u8; 4];
    reader.read_exact(&mut header).await?;
    let channel = header[1];
    let len = u16::from_be_bytes([header[2], header[3]]) as usize;

    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    Ok(Some((channel, payload)))
}

/// 单条 TCP 连接的写端句柄。
///
/// RTSP 响应、RTP、RTCP 都可能写入同一条连接。这里改成一个专职写任务
/// 持有 `OwnedWriteHalf`，其它任务只把完整的字节块投递到 channel：
///
/// - 不再有跨任务的 `AsyncMutex<OwnedWriteHalf>` 竞争；
/// - 每条消息是一个完整 `$` 帧，写任务保证不会把两个帧写交错；
/// - channel 满时通过背压自然限速，写任务出错则所有发送方收到 `Err`。
///
/// 队列容量按**消息条数**计算，所以每条消息必须足够小：RTP 路径按单个
/// 包投递（≤ `RTP_MAX_PACKET_SIZE`），不能把整个 AU 作为一条消息，否则
/// 256 条消息会随关键帧大小放大到几十 MB。
#[derive(Clone)]
pub struct WriterHandle {
    tx: mpsc::Sender<Vec<u8>>,
}

impl WriterHandle {
    /// channel 容量：最多积压 256 个 RTP 包（≤354KiB），而不是 256 个 AU。
    const CHANNEL_CAPACITY: usize = 256;

    pub fn spawn(mut write_half: OwnedWriteHalf) -> Self {
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(Self::CHANNEL_CAPACITY);
        tokio::spawn(async move {
            while let Some(buf) = rx.recv().await {
                if let Err(error) = write_half.write_all(&buf).await {
                    log::debug!("tcp writer closed: {}", error);
                    break;
                }
            }
        });
        Self { tx }
    }

    /// 投递一帧完整字节。连接已关闭时返回 `BrokenPipe`。
    pub async fn send(&self, buf: Vec<u8>) -> io::Result<()> {
        self.tx
            .send(buf)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "connection writer closed"))
    }
}

pub struct Connection<'a> {
    reader: BufReader<OwnedReadHalf>,
    writer: WriterHandle,
    pub session: Arc<Mutex<Session<'a>>>,
    auth: Arc<AuthConfig>,
}

impl<'a> Connection<'a> {
    pub fn new(
        reader: OwnedReadHalf,
        writer: WriterHandle,
        session: Arc<Mutex<Session<'a>>>,
        auth: Arc<AuthConfig>,
    ) -> Self {
        Connection {
            reader: BufReader::new(reader),
            writer,
            session,
            auth,
        }
    }

    pub fn reader(&mut self) -> &mut BufReader<OwnedReadHalf> {
        &mut self.reader
    }

    /// RTSP 响应和 RTP/RTCP 数据共用同一个写任务，保证写入不交错。
    pub fn writer(&self) -> WriterHandle {
        self.writer.clone()
    }

    pub fn get_session(&self) -> Arc<Mutex<Session<'a>>> {
        Arc::clone(&self.session)
    }

    pub fn auth(&self) -> &AuthConfig {
        &self.auth
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用内存读端构造一个既可能含 `$` 帧、也可能含 RTSP 文本的流。
    fn reader(bytes: &'static [u8]) -> BufReader<&'static [u8]> {
        BufReader::new(bytes)
    }

    #[tokio::test]
    async fn reads_interleaved_frame_and_leaves_text_intact() {
        let mut r = reader(b"$\x02\x00\x03abcGET / RTSP/1.0\r\n");

        let (channel, payload) = try_read_interleaved(&mut r).await.unwrap().unwrap();
        assert_eq!(channel, 2);
        assert_eq!(payload, b"abc");

        // 帧之后的 RTSP 文本没有被吃掉，也没有残留的 `$` 头字节。
        let mut line = String::new();
        r.read_line(&mut line).await.unwrap();
        assert_eq!(line, "GET / RTSP/1.0\r\n");
    }

    #[tokio::test]
    async fn leaves_text_untouched_when_not_interleaved() {
        let mut r = reader(b"OPTIONS * RTSP/1.0\r\n");

        assert!(try_read_interleaved(&mut r).await.unwrap().is_none());

        let mut line = String::new();
        r.read_line(&mut line).await.unwrap();
        assert_eq!(line, "OPTIONS * RTSP/1.0\r\n");
    }

    #[tokio::test]
    async fn handles_empty_payload() {
        let mut r = reader(b"$\x00\x00\x00next");

        let (channel, payload) = try_read_interleaved(&mut r).await.unwrap().unwrap();
        assert_eq!(channel, 0);
        assert!(payload.is_empty());

        let mut rest = [0u8; 4];
        r.read_exact(&mut rest).await.unwrap();
        assert_eq!(&rest, b"next");
    }

    #[tokio::test]
    async fn reports_truncated_frame() {
        // 声明 5 字节，实际只有 2 字节：不能静默成功，否则后续解析会错位。
        let mut r = reader(b"$\x01\x00\x05ab");
        let error = try_read_interleaved(&mut r).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }
}

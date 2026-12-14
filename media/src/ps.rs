//! MPEG-PS（Program Stream）解复用。
//!
//! 监控录像、GB28181 下发的 PS 文件通常是：
//!
//! - 视频：PES `stream_id = 0xE0`，PSM `stream_type = 0x1B`（H.264）或
//!   `0x24`（H.265）；
//! - 音频：PES `stream_id = 0xC0`，PSM `stream_type = 0x90`（G.711 A-law）、
//!   `0x91`（G.711 µ-law）或 `0x0F`（ADTS AAC）。
//!
//! 这里只拆容器，不重新编码：视频交给 `NaluScanner` 切 NAL 后复用
//! `AuIterator`，音频直接产出 G.711 帧或去掉 ADTS 头的 AAC 裸帧。
//!
//! 读取全程流式：`PsReader` 只保留一个解析缓冲，PES payload 现拆现用；
//! 循环播放时由各 source `seek(0)` 回到文件头。

use std::{future::Future, io, pin::Pin};

use bytes::{Buf, Bytes, BytesMut};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
};

use crate::{
    audio::{
        aac::{self, AdtsHeader},
        AudioCodec, AudioFrame, AudioSource, AudioTrackInfo,
    },
    codec::{
        au::{Codec, NaluSource, NextNaluFuture},
        parse::{NaluScanner, ParameterSet},
        sps::FrameRate,
    },
};

/// 一次探测最多读取的 PES 数。正常文件在开头几个 PES 内就能拿到
/// 参数集、PSM 和第一段音频；限制只是为了不把异常文件整段扫完。
const MAX_PROBE_PACKETS: usize = 1000;

/// 每次底层读取的块大小；`fill` 直接读进解析缓冲，不再经过临时块复制。
const READ_CHUNK: usize = 64 * 1024;

/// `is_ps_file` 扫描的文件头长度：要能跨过私有头找到 PS pack header。
const PS_DETECT_LEN: usize = 64 * 1024;

const PACK_START_CODE: u8 = 0xBA;
const SYSTEM_HEADER_START_CODE: u8 = 0xBB;
const PROGRAM_STREAM_MAP: u8 = 0xBC;
const PROGRAM_END: u8 = 0xB9;
const PADDING_STREAM: u8 = 0xBE;
const PRIVATE_STREAM_2: u8 = 0xBF;
const PRIVATE_STREAM_1: u8 = 0xBD;

/// PS 里视频 PES 的 stream_id 范围。
fn is_video_stream_id(id: u8) -> bool {
    (0xE0..=0xEF).contains(&id)
}

/// PS 里音频 PES 的 stream_id 范围。
fn is_audio_stream_id(id: u8) -> bool {
    (0xC0..=0xDF).contains(&id)
}

fn audio_codec_from_stream_type(stream_type: u8) -> Option<AudioCodec> {
    match stream_type {
        0x90 => Some(AudioCodec::Pcma),
        0x91 => Some(AudioCodec::Pcmu),
        // 0x11 是 AAC-LATM，本项目只支持 ADTS，不能当 AAC 处理。
        0x0F => Some(AudioCodec::Aac),
        _ => None,
    }
}

/// 探测结果。没有对应流时字段为 `None`。
#[derive(Debug, Clone, Default)]
pub struct Probe {
    pub video: Option<VideoProbe>,
    pub audio: Option<AudioProbe>,
}

#[derive(Debug, Clone)]
pub struct VideoProbe {
    pub codec: Codec,
    pub parameter_sets: ParameterSet,
    /// 由 PSM 中标准 AVC timing and HRD descriptor（tag `0x2A`）的
    /// `num_units_in_tick` 换算出的帧率；SPS 没有 VUI timing 时用它兜底。
    pub fps: Option<FrameRate>,
}

#[derive(Debug, Clone)]
pub struct AudioProbe {
    pub stream_id: u8,
    pub stream_type: Option<u8>,
    pub codec: AudioCodec,
}

/// 判断文件是否为 PS：在文件头里找 PS pack header（`00 00 01 BA`）。
///
/// 不能只看第一个 start code：文件开头可能有私有头（如海康 `IMKH`），
/// 私有头内部也可能出现 `00 00 01` 字节，所以必须找真正的 pack header。
/// 前 `PS_DETECT_LEN` 字节足够覆盖常见的私有头。
///
/// 裸 Annex-B 的 H.264/H.265 不会误判：NAL header 的 forbidden_zero_bit
/// 必为 0，`00 00 01` 后不可能是 `0xBA`，且 emulation prevention 保证
/// payload 里不出现 `00 00 01`。
pub async fn is_ps_file(path: &str) -> io::Result<bool> {
    let mut file = File::open(path).await?;
    let mut head = vec![0u8; PS_DETECT_LEN];
    let read = file.read(&mut head).await?;
    Ok(contains_pack_start_code(&head[..read]))
}

fn contains_pack_start_code(data: &[u8]) -> bool {
    data.windows(4)
        .any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && w[3] == PACK_START_CODE)
}

/// 如果是 PS 文件则探测视频/音频信息；普通裸码流/音频文件返回 `None`。
pub async fn probe_if_ps(path: &str) -> io::Result<Option<Probe>> {
    if !is_ps_file(path).await? {
        return Ok(None);
    }
    probe(path).await.map(Some)
}

/// 扫描 PS 开头，找到视频参数集和音频流信息。
pub async fn probe(path: &str) -> io::Result<Probe> {
    let mut reader = PsReader::open(path).await?;
    let mut scanner = NaluScanner::default();
    let mut params = ParamSets::default();
    let mut audio = None;
    let mut packets = 0usize;

    while let Some(packet) = reader.next_packet().await? {
        packets += 1;

        if is_video_stream_id(packet.stream_id) {
            scanner.push(&packet.payload);
            while let Some(nalu) = scanner.pop() {
                params.add(&nalu);
            }
        } else if is_audio_stream_id(packet.stream_id) && audio.is_none() {
            if let Some(codec) = detect_audio_codec(&packet) {
                audio = Some(AudioProbe {
                    stream_id: packet.stream_id,
                    stream_type: packet.stream_type,
                    codec,
                });
            }
        }

        let video_done = params.video_probe().is_some();
        let audio_known = audio.is_some() || (reader.saw_psm && !reader.has_audio_mapping());
        if video_done && audio_known {
            break;
        }
        if packets >= MAX_PROBE_PACKETS {
            break;
        }
    }

    // EOF 时缓冲里可能还有最后一条没有后续 start code 的 NALU。
    while let Some(nalu) = scanner.pop_tail() {
        params.add(&nalu);
    }

    let mut video = params.video_probe();
    if let Some(video) = &mut video {
        video.fps = reader.video_fps;
    }
    if video.is_none() {
        log::debug!("PS file {} has no H.264/H.265 parameter sets", path);
    }

    Ok(Probe { video, audio })
}

fn detect_audio_codec(packet: &PsPacket) -> Option<AudioCodec> {
    match packet.stream_type {
        Some(stream_type) => audio_codec_from_stream_type(stream_type),
        None => {
            // 没有 PSM 时只能靠码流猜：ADTS 有固定 syncword；G.711 没有帧头，
            // 按监控设备最常见的 A-law 处理。
            if find_adts_sync(&packet.payload).is_some() {
                Some(AudioCodec::Aac)
            } else {
                Some(AudioCodec::Pcma)
            }
        }
    }
}

/// PS 里拆出来的一个 PES packet。
struct PsPacket {
    stream_id: u8,
    stream_type: Option<u8>,
    /// 从解析缓冲切出来的视图，不复制 payload。
    payload: Bytes,
}

/// 流式 PS 解析器。
///
/// 只负责把容器拆成 PES payload；视频 NAL 切分和音频帧提取分别在
/// `PsVideoSource`、`PsAudioSource` 中完成。
struct PsReader {
    file: File,
    /// 尚未解析的字节。用 `BytesMut` 是为了 O(1) 消费，并直接接收底层读取。
    buf: BytesMut,
    /// PSM 里的 `elementary_stream_id -> stream_type` 映射。
    stream_types: Vec<(u8, u8)>,
    /// PSM 视频 `0x2A`（AVC timing and HRD descriptor）解析出的帧率。
    video_fps: Option<FrameRate>,
    /// 是否见过 PSM；用于判断「没有音频映射」是确定的还是还没读到。
    saw_psm: bool,
}

impl PsReader {
    async fn open(path: &str) -> io::Result<Self> {
        let file = File::open(path).await?;
        log::debug!("PsReader opened {}", path);
        Ok(Self {
            file,
            buf: BytesMut::with_capacity(READ_CHUNK),
            stream_types: Vec::new(),
            video_fps: None,
            saw_psm: false,
        })
    }

    async fn rewind(&mut self) -> io::Result<()> {
        self.file.seek(std::io::SeekFrom::Start(0)).await?;
        self.buf.clear();
        self.stream_types.clear();
        self.video_fps = None;
        self.saw_psm = false;
        Ok(())
    }

    fn stream_type(&self, stream_id: u8) -> Option<u8> {
        self.stream_types
            .iter()
            .rev()
            .find(|(id, _)| *id == stream_id)
            .map(|(_, stream_type)| *stream_type)
    }

    fn has_audio_mapping(&self) -> bool {
        self.stream_types.iter().any(|(id, stream_type)| {
            is_audio_stream_id(*id) && audio_codec_from_stream_type(*stream_type).is_some()
        })
    }

    async fn fill(&mut self) -> io::Result<bool> {
        // 直接读进 BytesMut 的剩余容量，避免 read_buf -> buf 的复制。
        self.buf.reserve(READ_CHUNK);
        let read = self.file.read_buf(&mut self.buf).await?;
        Ok(read != 0)
    }

    /// 保证缓冲至少有 `len` 字节；不足时继续读，EOF 返回 `false`。
    async fn ensure(&mut self, len: usize) -> io::Result<bool> {
        while self.buf.len() < len {
            if !self.fill().await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn consume(&mut self, len: usize) {
        let len = len.min(self.buf.len());
        self.buf.advance(len);
    }

    /// 定位下一个 start code，返回其 id；不消费它，后续解析仍从 start code 开始。
    async fn next_start_code(&mut self) -> io::Result<Option<u8>> {
        loop {
            if !self.ensure(4).await? {
                return Ok(None);
            }

            let Some(pos) = find_start_prefix(&self.buf) else {
                // 没有完整 start code：保留末尾 2 字节（可能是跨 read 的
                // `00 00`），前面的垃圾丢掉。
                let keep = self.buf.len().saturating_sub(2);
                self.consume(keep);
                if !self.fill().await? {
                    return Ok(None);
                }
                continue;
            };
            if pos > 0 {
                self.consume(pos);
                if !self.ensure(4).await? {
                    return Ok(None);
                }
            }
            return Ok(Some(self.buf[3]));
        }
    }

    /// 读下一个 PES。EOF 返回 `Ok(None)`。
    async fn next_packet(&mut self) -> io::Result<Option<PsPacket>> {
        loop {
            let Some(start_code) = self.next_start_code().await? else {
                return Ok(None);
            };
            match start_code {
                PACK_START_CODE => {
                    self.skip_pack_header().await?;
                }
                SYSTEM_HEADER_START_CODE => {
                    self.skip_length_prefixed(4).await?;
                }
                PROGRAM_STREAM_MAP => {
                    self.read_program_stream_map().await?;
                }
                PROGRAM_END => {
                    self.consume(4);
                }
                PADDING_STREAM | PRIVATE_STREAM_2 => {
                    self.skip_length_prefixed(4).await?;
                }
                PRIVATE_STREAM_1 | 0xC0..=0xEF | 0xF0..=0xFF => {
                    let payload = self.read_pes().await?;
                    return Ok(payload.map(|payload| PsPacket {
                        stream_id: start_code,
                        stream_type: self.stream_type(start_code),
                        payload,
                    }));
                }
                _ => {
                    // 不认识的 start code / 裸数据，跳过 4 字节继续找。
                    self.consume(4);
                }
            }
        }
    }

    /// 只读指定 stream_id 的 PES payload；其它 PES 跳过且不复制 payload。
    ///
    /// 音频源只需要音频 PES，用这个接口可以避免把每条视频 PES 都拆出来。
    async fn next_payload_for(&mut self, stream_id: u8) -> io::Result<Option<Bytes>> {
        loop {
            let Some(start_code) = self.next_start_code().await? else {
                return Ok(None);
            };
            match start_code {
                PACK_START_CODE => {
                    self.skip_pack_header().await?;
                }
                SYSTEM_HEADER_START_CODE => {
                    self.skip_length_prefixed(4).await?;
                }
                PROGRAM_STREAM_MAP => {
                    self.read_program_stream_map().await?;
                }
                PROGRAM_END => {
                    self.consume(4);
                }
                PADDING_STREAM | PRIVATE_STREAM_2 => {
                    self.skip_length_prefixed(4).await?;
                }
                PRIVATE_STREAM_1 | 0xC0..=0xEF | 0xF0..=0xFF => {
                    if start_code == stream_id {
                        return self.read_pes().await;
                    }
                    self.skip_pes().await?;
                }
                _ => {
                    self.consume(4);
                }
            }
        }
    }

    async fn skip_pack_header(&mut self) -> io::Result<()> {
        if !self.ensure(5).await? {
            self.buf.clear();
            return Ok(());
        }

        let version = self.buf[4];
        let total = if version & 0xC0 == 0x40 {
            // MPEG-2 pack header：14 字节 + stuffing。
            if !self.ensure(14).await? {
                self.buf.clear();
                return Ok(());
            }
            14 + (self.buf[13] & 0x07) as usize
        } else if version & 0xF0 == 0x20 {
            // MPEG-1 pack header 固定 12 字节。
            12
        } else {
            // 头不合法，至少跳过 start code，避免死循环。
            4
        };

        if !self.ensure(total).await? {
            self.buf.clear();
            return Ok(());
        }
        self.consume(total);
        Ok(())
    }

    async fn skip_length_prefixed(&mut self, prefix_len: usize) -> io::Result<()> {
        if !self.ensure(prefix_len + 2).await? {
            self.buf.clear();
            return Ok(());
        }
        let len = be16(&self.buf[prefix_len..prefix_len + 2]) as usize;
        let total = prefix_len + 2 + len;
        if !self.ensure(total).await? {
            self.buf.clear();
            return Ok(());
        }
        self.consume(total);
        Ok(())
    }

    async fn read_program_stream_map(&mut self) -> io::Result<()> {
        if !self.ensure(6).await? {
            self.buf.clear();
            return Ok(());
        }
        let len = be16(&self.buf[4..6]) as usize;
        let total = 6 + len;
        if !self.ensure(total).await? {
            self.buf.clear();
            return Ok(());
        }

        self.stream_types.clear();
        self.saw_psm = true;
        self.video_fps = parse_program_stream_map(&self.buf[6..total], &mut self.stream_types);
        self.consume(total);
        Ok(())
    }

    /// 取出 PES 的 header+payload 视图（从 `buf` 切出，不复制）。
    async fn read_pes(&mut self) -> io::Result<Option<Bytes>> {
        if !self.ensure(6).await? {
            self.buf.clear();
            return Ok(None);
        }

        let pes_len = be16(&self.buf[4..6]) as usize;
        let body = if pes_len > 0 {
            let total = 6 + pes_len;
            if self.ensure(total).await? {
                self.buf.split_to(total).freeze().slice(6..)
            } else {
                // 文件尾截断：把剩余字节当 payload，能放多少放多少。
                self.buf.split().freeze().slice(6..)
            }
        } else {
            // PES_packet_length == 0：视频帧超过 65535 字节时常见，payload
            // 一直延伸到下一个 PS 结构 start code。
            let mut scan = 6usize;
            loop {
                if let Some(pos) = find_ps_boundary_from(&self.buf, scan) {
                    break self.buf.split_to(pos).freeze().slice(6..);
                }
                // 末尾不足 4 字节的 start code 可能跨 read，下一轮从这里重扫。
                scan = self.buf.len().saturating_sub(3);
                if !self.fill().await? {
                    break self.buf.split().freeze().slice(6..);
                }
            }
        };

        Ok(Some(parse_pes_payload(body)))
    }

    /// 跳过一个 PES，不创建 payload 视图也不复制。
    async fn skip_pes(&mut self) -> io::Result<()> {
        if !self.ensure(6).await? {
            self.buf.clear();
            return Ok(());
        }

        let pes_len = be16(&self.buf[4..6]) as usize;
        if pes_len > 0 {
            let total = 6 + pes_len;
            if !self.ensure(total).await? {
                self.buf.clear();
                return Ok(());
            }
            self.consume(total);
        } else {
            let mut scan = 6usize;
            loop {
                if let Some(pos) = find_ps_boundary_from(&self.buf, scan) {
                    self.consume(pos);
                    return Ok(());
                }
                scan = self.buf.len().saturating_sub(3);
                if !self.fill().await? {
                    self.buf.clear();
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

fn be16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

/// 找 `00 00 01` 前缀。
fn find_start_prefix(data: &[u8]) -> Option<usize> {
    if data.len() < 3 {
        return None;
    }
    (0..=data.len() - 3).find(|&i| data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1)
}

/// 在无长度 PES 的 payload 里找下一个 PS 结构的 start code。
///
/// H.264/H.265 的 NAL payload 有 emulation prevention，不会出现
/// `00 00 01`；而 PS 结构 start code 的 stream_id 都 >= 0xB9，NAL header
/// 的 forbidden_zero 一定是 0（< 0x80），所以只认 `00 00 01` 后面
/// >= 0xB9 的字节，不会把 NAL start code 误当容器边界。
///
/// 从 `from` 开始找，避免每轮 `fill` 后重扫已检查过的字节。
fn find_ps_boundary_from(data: &[u8], from: usize) -> Option<usize> {
    if from + 4 > data.len() {
        return None;
    }
    (from..=data.len() - 4)
        .find(|&i| data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 && data[i + 3] >= 0xB9)
}

fn parse_program_stream_map(body: &[u8], out: &mut Vec<(u8, u8)>) -> Option<FrameRate> {
    // body: current_next/version(1) + reserved/marker(1) +
    //       program_stream_info_length(2) + info + es_map_length(2) + entries + CRC32
    if body.len() < 4 {
        return None;
    }
    let program_info_len = be16(&body[2..4]) as usize;
    let mut pos = 4 + program_info_len;
    if pos + 2 > body.len() {
        return None;
    }
    let es_map_len = be16(&body[pos..pos + 2]) as usize;
    pos += 2;
    let end = (pos + es_map_len).min(body.len());

    let mut video_fps = None;
    while pos + 4 <= end {
        let stream_type = body[pos];
        let stream_id = body[pos + 1];
        let info_len = be16(&body[pos + 2..pos + 4]) as usize;
        let info = &body[pos + 4..(pos + 4 + info_len).min(end)];
        if (is_video_stream_id(stream_id)
            || is_audio_stream_id(stream_id)
            || stream_id == PRIVATE_STREAM_1)
            && stream_type != 0
        {
            out.push((stream_id, stream_type));
        }
        if is_video_stream_id(stream_id) && video_fps.is_none() {
            video_fps = parse_timing_fps(info);
        }

        let next = pos + 4 + info_len;
        if next <= pos || next > end {
            break;
        }
        pos = next;
    }
    video_fps
}

/// 从视频 ES_info 里找标准的 AVC timing and HRD descriptor（tag `0x2A`）。
///
/// `0x2A` 不是私有 tag：ISO/IEC 13818-1 / ITU-T H.222.0 的 Table 2-45 把它
/// 定义为 `AVC timing and HRD descriptor`，语法见 Table 2-93。在
/// `90kHz_flag = 1` 时，payload 前 7 字节依次是：
///
/// - `hrd_management_valid_flag(1)` / `reserved(6)` / `picture_and_timing_info_present(1)`
/// - `90kHz_flag(1)` / `reserved(7)`
/// - `num_units_in_tick(32)`，位于描述符 tag 起算的 `+4..+8`
/// - `fixed_frame_rate_flag(1)` / `temporal_poc_flag(1)` /
///   `picture_to_display_conversion_flag(1)` / `reserved(5)`
///
/// 海康/国标资料把这个字段描述成「以 1/45000 秒为单位的帧间隔」，其实是同一
/// 个数字的另一种写法：VUI 帧率公式是 `fps = 90000 / (2 * num_units_in_tick)`，
/// 也就是 `45000 / num_units_in_tick`。描述符后面若还有字节（海康样本里是
/// 宽高 / 8 等私有尾巴），这里不需要解析。
fn parse_timing_fps(info: &[u8]) -> Option<FrameRate> {
    let mut pos = 0;
    while pos + 2 <= info.len() {
        let tag = info[pos];
        let len = info[pos + 1] as usize;
        let payload_end = pos + 2 + len;
        if payload_end > info.len() {
            break;
        }
        if tag == 0x2A && len >= 6 {
            // payload 的 +2..+6，即描述符 tag 起算的 +4..+8：num_units_in_tick。
            // 标准只定义到 payload 的 +7，后面的字节是厂商扩展，直接忽略。
            let num_units_in_tick =
                u32::from_be_bytes([info[pos + 4], info[pos + 5], info[pos + 6], info[pos + 7]]);
            // 与 90000 / (2 * num_units_in_tick) 等价，FrameRate 会自动约分。
            if let Some(fps) = FrameRate::new(45000, num_units_in_tick) {
                return Some(fps);
            }
        }
        pos = payload_end;
    }
    None
}

/// 去掉 PES 头，返回 elementary stream payload。
fn parse_pes_payload(body: Bytes) -> Bytes {
    // MPEG-2 PES：flags(1) + flags(1) + header_data_length(1) + optional fields。
    if body.len() >= 3 && body[0] & 0xC0 == 0x80 {
        let header_len = body[2] as usize;
        let start = 3 + header_len;
        if start <= body.len() {
            return body.slice(start..);
        }
        return Bytes::new();
    }
    // MPEG-1 PES 没有这套 flags 头；H.264/H.265 PS 不会走到这里。
    // 原样返回，尽量不丢数据。
    body
}

/// PS 视频源：把视频 PES 的 payload 拼起来，按 Annex-B 切 NALU。
pub struct PsVideoSource {
    reader: PsReader,
    scanner: NaluScanner,
    infinite: bool,
    emitted_since_rewind: bool,
}

impl PsVideoSource {
    pub async fn open(path: &str, infinite: bool) -> io::Result<Self> {
        Ok(Self {
            reader: PsReader::open(path).await?,
            scanner: NaluScanner::default(),
            infinite,
            emitted_since_rewind: false,
        })
    }

    async fn next_nalu_inner(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            if let Some(nalu) = self.scanner.pop() {
                self.emitted_since_rewind = true;
                return Ok(Some(nalu));
            }

            self.scanner.trim_prefix();

            match self.reader.next_packet().await? {
                Some(packet) if is_video_stream_id(packet.stream_id) => {
                    self.scanner.push(&packet.payload);
                }
                Some(_) => {}
                None => {
                    // 文件尾：先吐出最后一条没有后继 start code 的 NALU。
                    if let Some(nalu) = self.scanner.pop_tail() {
                        self.emitted_since_rewind = true;
                        if self.infinite {
                            self.reader.rewind().await?;
                            self.scanner.clear();
                            self.emitted_since_rewind = false;
                        }
                        return Ok(Some(nalu));
                    }

                    if self.infinite {
                        // 整轮没有视频 NALU（空 PS / 只有音频）：再回卷也
                        // 没有新内容，直接结束，避免忙循环。
                        if !self.emitted_since_rewind {
                            return Ok(None);
                        }
                        self.reader.rewind().await?;
                        self.scanner.clear();
                        self.emitted_since_rewind = false;
                        continue;
                    }
                    return Ok(None);
                }
            }
        }
    }
}

impl NaluSource for PsVideoSource {
    fn next_nalu<'a>(&'a mut self) -> NextNaluFuture<'a> {
        Box::pin(async move { self.next_nalu_inner().await })
    }
}

/// PS 音频源：G.711 按 160 字节（20ms @ 8kHz）切帧，AAC 按 ADTS 帧切。
pub struct PsAudioSource {
    reader: PsReader,
    stream_id: u8,
    kind: AudioKind,
    info: AudioTrackInfo,
    pending: Vec<u8>,
    infinite: bool,
    emitted_since_rewind: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioKind {
    G711,
    Aac,
}

struct AudioScan {
    probe: AudioProbe,
    adts: Option<AdtsHeader>,
}

impl PsAudioSource {
    pub async fn open(path: &str, infinite: bool) -> io::Result<Self> {
        let scan = scan_audio(path).await?;
        let info = match scan.probe.codec {
            AudioCodec::Pcma | AudioCodec::Pcmu => AudioTrackInfo {
                codec: scan.probe.codec,
                payload_type: scan.probe.codec.payload_type(),
                clock_rate: scan.probe.codec.clock_rate(),
                channels: 1,
                samples_per_frame: 160,
                fmtp: None,
            },
            AudioCodec::Aac => {
                let header = scan.adts.as_ref().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "PS AAC stream has no ADTS header",
                    )
                })?;
                aac::track_info_from_adts(header)
            }
        };

        log::debug!(
            "PS audio: stream_id=0x{:02X}, stream_type={:?}, codec={:?}",
            scan.probe.stream_id,
            scan.probe.stream_type,
            scan.probe.codec
        );

        Ok(Self {
            reader: PsReader::open(path).await?,
            stream_id: scan.probe.stream_id,
            kind: if scan.probe.codec == AudioCodec::Aac {
                AudioKind::Aac
            } else {
                AudioKind::G711
            },
            info,
            pending: Vec::new(),
            infinite,
            emitted_since_rewind: false,
        })
    }

    /// 读当前音频 stream 的下一个 PES payload，其它 stream 跳过且不复制。
    async fn next_payload(&mut self) -> io::Result<Option<Bytes>> {
        self.reader.next_payload_for(self.stream_id).await
    }

    /// EOF 后如果允许循环就回到文件头；返回是否成功回卷。
    async fn rewind_if_looping(&mut self) -> io::Result<bool> {
        if self.infinite && self.emitted_since_rewind {
            self.reader.rewind().await?;
            self.pending.clear();
            self.emitted_since_rewind = false;
            return Ok(true);
        }
        Ok(false)
    }

    fn take_g711(&mut self) -> Option<AudioFrame> {
        if self.pending.len() < 160 {
            return None;
        }
        let data: Vec<u8> = self.pending.drain(..160).collect();
        self.emitted_since_rewind = true;
        Some(AudioFrame {
            data,
            samples: 160,
            au_header: None,
        })
    }

    /// 从缓冲里取一个完整 ADTS 帧；不完整返回 `None`，头部非法时丢掉
    /// 一个字节继续找 syncword。
    fn take_aac(&mut self) -> io::Result<Option<AudioFrame>> {
        loop {
            let Some(pos) = find_adts_sync(&self.pending) else {
                // 没有 syncword：保留最后 1 字节，可能是跨 PES 的 0xFF。
                let keep = self.pending.len().saturating_sub(1);
                self.pending.drain(..keep);
                return Ok(None);
            };
            if pos > 0 {
                self.pending.drain(..pos);
            }
            if self.pending.len() < 7 {
                return Ok(None);
            }

            let header = match parse_adts_header7(&self.pending[..7]) {
                Ok(header) => header,
                Err(_) => {
                    // 假 syncword：跳过 1 字节重新找。
                    self.pending.remove(0);
                    continue;
                }
            };
            if header.frame_length > 1024 * 1024 {
                self.pending.remove(0);
                continue;
            }
            if self.pending.len() < header.frame_length {
                return Ok(None);
            }

            let data = self.pending[header.header_len..header.frame_length].to_vec();
            self.pending.drain(..header.frame_length);
            let au_header = match aac::au_header(data.len()) {
                Ok(header) => header,
                Err(error) => {
                    log::debug!("skip AAC frame: {error}");
                    return Ok(None);
                }
            };
            self.emitted_since_rewind = true;
            return Ok(Some(AudioFrame {
                data,
                samples: header.samples,
                au_header: Some(au_header),
            }));
        }
    }

    async fn next_frame_inner(&mut self) -> Option<AudioFrame> {
        loop {
            match self.kind {
                AudioKind::G711 => {
                    if let Some(frame) = self.take_g711() {
                        return Some(frame);
                    }
                }
                AudioKind::Aac => match self.take_aac() {
                    Ok(Some(frame)) => return Some(frame),
                    Ok(None) => {}
                    Err(error) => {
                        log::debug!("read PS AAC frame failed: {error}");
                        return None;
                    }
                },
            }

            match self.next_payload().await {
                Ok(Some(payload)) => self.pending.extend_from_slice(&payload),
                Ok(None) => match self.rewind_if_looping().await {
                    Ok(true) => continue,
                    Ok(false) => return None,
                    Err(error) => {
                        log::debug!("rewind PS audio failed: {error}");
                        return None;
                    }
                },
                Err(error) => {
                    log::debug!("read PS audio failed: {error}");
                    return None;
                }
            }
        }
    }
}

impl AudioSource for PsAudioSource {
    fn info(&self) -> &AudioTrackInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Pin<Box<dyn Future<Output = Option<AudioFrame>> + Send + '_>> {
        Box::pin(self.next_frame_inner())
    }
}

/// 扫描 PS，找到第一条可用音频流及其 ADTS 头（AAC 时）。
async fn scan_audio(path: &str) -> io::Result<AudioScan> {
    let mut reader = PsReader::open(path).await?;
    let mut pending = Vec::new();
    let mut packets = 0usize;

    while let Some(packet) = reader.next_packet().await? {
        if !is_audio_stream_id(packet.stream_id) {
            continue;
        }
        packets += 1;

        let codec = match packet.stream_type {
            Some(stream_type) => audio_codec_from_stream_type(stream_type),
            None => {
                if find_adts_sync(&packet.payload).is_some() {
                    Some(AudioCodec::Aac)
                } else {
                    Some(AudioCodec::Pcma)
                }
            }
        };

        match codec {
            Some(AudioCodec::Pcma) | Some(AudioCodec::Pcmu) => {
                return Ok(AudioScan {
                    probe: AudioProbe {
                        stream_id: packet.stream_id,
                        stream_type: packet.stream_type,
                        codec: codec.unwrap(),
                    },
                    adts: None,
                });
            }
            Some(AudioCodec::Aac) => {
                pending.extend_from_slice(&packet.payload);
                let Some(pos) = find_adts_sync(&pending) else {
                    if packets >= MAX_PROBE_PACKETS {
                        break;
                    }
                    continue;
                };
                if pos > 0 {
                    pending.drain(..pos);
                }
                if pending.len() < 7 {
                    continue;
                }
                let header = match parse_adts_header7(&pending[..7]) {
                    Ok(header) => header,
                    Err(_) => {
                        pending.remove(0);
                        continue;
                    }
                };
                return Ok(AudioScan {
                    probe: AudioProbe {
                        stream_id: packet.stream_id,
                        stream_type: packet.stream_type,
                        codec: AudioCodec::Aac,
                    },
                    adts: Some(header),
                });
            }
            None => {}
        }

        if packets >= MAX_PROBE_PACKETS {
            break;
        }
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("no supported audio stream in PS file {path}"),
    ))
}

fn parse_adts_header7(header: &[u8]) -> io::Result<AdtsHeader> {
    let header: [u8; 7] = header
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "short ADTS header"))?;
    aac::parse_adts_header(&header)
}

fn find_adts_sync(data: &[u8]) -> Option<usize> {
    if data.len() < 2 {
        return None;
    }
    (0..=data.len() - 2).find(|&i| data[i] == 0xFF && data[i + 1] & 0xF0 == 0xF0)
}

/// 收集 SPS/PPS/VPS 并判断码流是 H.264 还是 H.265。
#[derive(Default)]
struct ParamSets {
    h264_sps: Option<Vec<u8>>,
    h264_pps: Option<Vec<u8>>,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl ParamSets {
    fn add(&mut self, nalu: &[u8]) {
        if nalu.len() < 2 {
            return;
        }
        match nalu[0] & 0x1F {
            7 => self.h264_sps = Some(nalu.to_vec()),
            8 => self.h264_pps = Some(nalu.to_vec()),
            _ => {}
        }
        match (nalu[0] & 0x7E) >> 1 {
            32 => self.vps = Some(nalu.to_vec()),
            33 => self.sps = Some(nalu.to_vec()),
            34 => self.pps = Some(nalu.to_vec()),
            _ => {}
        }
    }

    fn video_probe(&self) -> Option<VideoProbe> {
        if let (Some(sps), Some(pps)) = (&self.h264_sps, &self.h264_pps) {
            return Some(VideoProbe {
                codec: Codec::H264,
                parameter_sets: ParameterSet::H264 {
                    sps: sps.clone(),
                    pps: pps.clone(),
                },
                fps: None,
            });
        }
        if let (Some(vps), Some(sps), Some(pps)) = (&self.vps, &self.sps, &self.pps) {
            return Some(VideoProbe {
                codec: Codec::H265,
                parameter_sets: ParameterSet::H265 {
                    vps: vps.clone(),
                    sps: sps.clone(),
                    pps: pps.clone(),
                },
                fps: None,
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::au::{AuIterator, NaluSource};
    use crate::codec::sps::FrameRate;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_file(bytes: &[u8]) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("mini_rtsp_ps_{}_{}.ps", std::process::id(), n));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn pack_header() -> Vec<u8> {
        // MPEG-2 pack header，无 stuffing。
        vec![
            0x00, 0x00, 0x01, 0xBA, 0x44, 0x00, 0x04, 0x00, 0x04, 0x01, 0x01, 0x89, 0xC3, 0xF8,
        ]
    }

    fn psm(audio_type: Option<u8>) -> Vec<u8> {
        psm_with_interval(audio_type, None)
    }

    fn psm_with_interval(audio_type: Option<u8>, num_units: Option<u32>) -> Vec<u8> {
        let mut video_info = Vec::new();
        if let Some(num_units) = num_units {
            // 标准 AVC timing and HRD descriptor：picture_and_timing_info_present=1、
            // 90kHz_flag=1，后跟 num_units_in_tick；末尾 3 字节模拟海康扩展。
            video_info.extend_from_slice(&[0x2A, 0x0A, 0x7F, 0xFF]);
            video_info.extend_from_slice(&num_units.to_be_bytes());
            video_info.extend_from_slice(&[0x1F, 0xFE, 0xF0, 0x87]);
        }
        let mut entries = vec![0x1B, 0xE0];
        entries.extend_from_slice(&(video_info.len() as u16).to_be_bytes());
        entries.extend_from_slice(&video_info);
        if let Some(stream_type) = audio_type {
            entries.extend_from_slice(&[stream_type, 0xC0, 0x00, 0x00]);
        }
        let mut body = vec![0xE0, 0xFF, 0x00, 0x00];
        body.extend_from_slice(&(entries.len() as u16).to_be_bytes());
        body.extend_from_slice(&entries);
        body.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);

        let mut out = vec![0x00, 0x00, 0x01, 0xBC];
        out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn pts_bytes(pts: u64) -> [u8; 5] {
        let pts = pts & ((1 << 33) - 1);
        [
            0x21 | (((pts >> 30) & 0x07) as u8) << 1,
            (pts >> 22) as u8,
            0x01 | ((((pts >> 15) & 0x7F) as u8) << 1),
            (pts >> 7) as u8,
            0x01 | (((pts & 0x7F) as u8) << 1),
        ]
    }

    fn pes(stream_id: u8, payload: &[u8], pts: Option<u64>) -> Vec<u8> {
        let mut body = Vec::new();
        match pts {
            Some(pts) => {
                body.extend_from_slice(&[0x80, 0x80, 0x05]);
                body.extend_from_slice(&pts_bytes(pts));
            }
            None => body.extend_from_slice(&[0x80, 0x00, 0x00]),
        }
        body.extend_from_slice(payload);

        let mut out = vec![0x00, 0x00, 0x01, stream_id];
        out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn unbounded_pes(stream_id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0x00, 0x00, 0x01, stream_id, 0x00, 0x00, 0x80, 0x80, 0x05];
        out.extend_from_slice(&pts_bytes(0));
        out.extend_from_slice(payload);
        out
    }

    fn annex_b(nalus: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nalu in nalus {
            out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            out.extend_from_slice(nalu);
        }
        out
    }

    fn adts_header(sample_rate_index: u8, channels: u8, frame_length: usize) -> [u8; 7] {
        [
            0xFF,
            0xF1,
            (1 << 6) | (sample_rate_index << 2) | ((channels >> 2) & 0x01),
            ((channels & 0x03) << 6) | (((frame_length >> 11) & 0x03) as u8),
            ((frame_length >> 3) & 0xFF) as u8,
            (((frame_length & 0x07) << 5) | 0x1F) as u8,
            0xFC,
        ]
    }

    fn build_ps(video: &[&[u8]], audio: Option<(u8, &[u8])>) -> Vec<u8> {
        let mut out = pack_header();
        out.extend_from_slice(&psm(audio.map(|(stream_type, _)| stream_type)));
        out.extend_from_slice(&pack_header());
        out.extend_from_slice(&pes(0xE0, &annex_b(video), Some(0)));
        if let Some((_, bytes)) = audio {
            out.extend_from_slice(&pack_header());
            out.extend_from_slice(&pes(0xC0, bytes, Some(0)));
        }
        out
    }

    #[tokio::test]
    async fn probe_detects_h264_and_g711() {
        let sps = [0x67, 0x42, 0x00, 0x1E];
        let pps = [0x68, 0xCE, 0x3C, 0x80];
        let idr = [0x65, 0x88, 0x84];
        let audio = vec![0xD5; 320];
        let bytes = build_ps(&[&sps, &pps, &idr], Some((0x90, &audio)));
        let path = temp_file(&bytes);

        let probe = probe(path.to_str().unwrap()).await.unwrap();
        let video = probe.video.unwrap();
        assert_eq!(video.codec, Codec::H264);
        match video.parameter_sets {
            ParameterSet::H264 {
                sps: got_sps,
                pps: got_pps,
            } => {
                assert_eq!(got_sps, sps);
                assert_eq!(got_pps, pps);
            }
            _ => panic!("expected H.264"),
        }
        let audio = probe.audio.unwrap();
        assert_eq!(audio.stream_id, 0xC0);
        assert_eq!(audio.stream_type, Some(0x90));
        assert_eq!(audio.codec, AudioCodec::Pcma);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn probe_reads_fps_from_psm_timing_descriptor() {
        let sps = [0x67, 0x42, 0x00, 0x1E];
        let pps = [0x68, 0xCE, 0x3C, 0x80];
        let idr = [0x65, 0x88, 0x84];
        let mut bytes = pack_header();
        bytes.extend_from_slice(&psm_with_interval(Some(0x90), Some(3000)));
        bytes.extend_from_slice(&pack_header());
        bytes.extend_from_slice(&pes(0xE0, &annex_b(&[&sps, &pps, &idr]), Some(0)));
        bytes.extend_from_slice(&pack_header());
        bytes.extend_from_slice(&pes(0xC0, &[0xD5; 160], Some(0)));
        let path = temp_file(&bytes);

        let probe = probe(path.to_str().unwrap()).await.unwrap();
        assert_eq!(probe.video.unwrap().fps, FrameRate::new(15, 1));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn ps_video_source_splits_nalus() {
        let sps = [0x67, 0x42, 0x00, 0x1E];
        let pps = [0x68, 0xCE, 0x3C, 0x80];
        let idr = [0x65, 0x88, 0x84];
        let bytes = build_ps(&[&sps, &pps, &idr], Some((0x90, &[0xD5; 160])));
        let path = temp_file(&bytes);

        let mut source = PsVideoSource::open(path.to_str().unwrap(), false)
            .await
            .unwrap();
        assert_eq!(source.next_nalu().await.unwrap().unwrap(), sps);
        assert_eq!(source.next_nalu().await.unwrap().unwrap(), pps);
        assert_eq!(source.next_nalu().await.unwrap().unwrap(), idr);
        assert!(source.next_nalu().await.unwrap().is_none());

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn audio_source_emits_20ms_g711_frames() {
        let audio = vec![0xD5; 320];
        let bytes = build_ps(
            &[
                &[0x67, 0x42, 0x00, 0x1E],
                &[0x68, 0xCE, 0x3C, 0x80],
                &[0x65, 0x88],
            ],
            Some((0x90, &audio)),
        );
        let path = temp_file(&bytes);

        let mut source = PsAudioSource::open(path.to_str().unwrap(), false)
            .await
            .unwrap();
        assert_eq!(source.info().codec, AudioCodec::Pcma);
        assert_eq!(source.info().payload_type, 8);
        assert_eq!(source.info().clock_rate, 8000);

        let first = source.next_frame().await.unwrap();
        assert_eq!(first.data.len(), 160);
        assert_eq!(first.data, vec![0xD5; 160]);
        assert_eq!(first.samples, 160);
        assert!(first.au_header.is_none());

        let second = source.next_frame().await.unwrap();
        assert_eq!(second.data, vec![0xD5; 160]);
        assert!(source.next_frame().await.is_none());

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn unbounded_video_pes_ends_at_next_pack_header() {
        let nalu1 = [0x65, 0x88, 0x01];
        let nalu2 = [0x41, 0x9A, 0x02];
        let mut bytes = pack_header();
        bytes.extend_from_slice(&psm(None));
        bytes.extend_from_slice(&pack_header());
        bytes.extend_from_slice(&unbounded_pes(0xE0, &annex_b(&[&nalu1])));
        bytes.extend_from_slice(&pack_header());
        bytes.extend_from_slice(&pes(0xE0, &annex_b(&[&nalu2]), Some(3600)));
        let path = temp_file(&bytes);

        let mut source = PsVideoSource::open(path.to_str().unwrap(), false)
            .await
            .unwrap();
        assert_eq!(source.next_nalu().await.unwrap().unwrap(), nalu1);
        assert_eq!(source.next_nalu().await.unwrap().unwrap(), nalu2);
        assert!(source.next_nalu().await.unwrap().is_none());

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn aac_audio_is_unwrapped_from_adts() {
        let raw = [0x11, 0x22, 0x33, 0x44];
        let header = adts_header(4, 2, 7 + raw.len());
        let mut audio = header.to_vec();
        audio.extend_from_slice(&raw);
        let bytes = build_ps(
            &[
                &[0x67, 0x42, 0x00, 0x1E],
                &[0x68, 0xCE, 0x3C, 0x80],
                &[0x65, 0x88],
            ],
            Some((0x0F, &audio)),
        );
        let path = temp_file(&bytes);

        let probe = probe(path.to_str().unwrap()).await.unwrap();
        assert_eq!(probe.audio.unwrap().codec, AudioCodec::Aac);

        let mut source = PsAudioSource::open(path.to_str().unwrap(), false)
            .await
            .unwrap();
        assert_eq!(source.info().codec, AudioCodec::Aac);
        assert_eq!(source.info().clock_rate, 44100);
        let frame = source.next_frame().await.unwrap();
        assert_eq!(frame.data, raw);
        assert_eq!(frame.samples, 1024);
        assert!(frame.au_header.is_some());
        assert!(source.next_frame().await.is_none());

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn imkh_private_prefix_is_skipped() {
        let mut bytes = b"IMKH\x00\x00\x00\x00private-prefix-padding".to_vec();
        bytes.resize(40, 0);
        bytes.extend_from_slice(&build_ps(
            &[
                &[0x67, 0x42, 0x00, 0x1E],
                &[0x68, 0xCE, 0x3C, 0x80],
                &[0x65, 0x88],
            ],
            Some((0x90, &[0xD5; 160])),
        ));
        let path = temp_file(&bytes);

        assert!(is_ps_file(path.to_str().unwrap()).await.unwrap());
        let probe = probe(path.to_str().unwrap()).await.unwrap();
        assert_eq!(probe.video.unwrap().codec, Codec::H264);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn private_prefix_with_start_code_bytes_is_skipped() {
        // 私有头内部含 `00 00 01`（但不是 pack header），真正的 pack 在其后。
        // 旧逻辑只看第一个 start code，会把这种文件误判为非 PS。
        let mut bytes = b"PRIV\x00\x00\x01\x00tail".to_vec();
        bytes.extend_from_slice(&build_ps(
            &[
                &[0x67, 0x42, 0x00, 0x1E],
                &[0x68, 0xCE, 0x3C, 0x80],
                &[0x65, 0x88],
            ],
            Some((0x90, &[0xD5; 160])),
        ));
        let path = temp_file(&bytes);

        assert!(is_ps_file(path.to_str().unwrap()).await.unwrap());
        let probe = probe(path.to_str().unwrap()).await.unwrap();
        assert_eq!(probe.video.unwrap().codec, Codec::H264);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn raw_annex_b_is_not_detected_as_ps() {
        let bytes = annex_b(&[&[0x67, 0x42, 0x00, 0x1E], &[0x68, 0xCE]]);
        let path = temp_file(&bytes);
        assert!(!is_ps_file(path.to_str().unwrap()).await.unwrap());
        assert!(probe_if_ps(path.to_str().unwrap()).await.unwrap().is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn video_source_can_feed_au_iterator() {
        let sps = [0x67, 0x42, 0x00, 0x1E];
        let pps = [0x68, 0xCE, 0x3C, 0x80];
        let idr = [0x65, 0x88, 0x84];
        let p = [0x41, 0x9A];
        let bytes = build_ps(&[&sps, &pps, &idr, &p], None);
        let path = temp_file(&bytes);

        let source = PsVideoSource::open(path.to_str().unwrap(), false)
            .await
            .unwrap();
        let mut aus = AuIterator::new(Box::new(source) as Box<dyn NaluSource>, Codec::H264);
        let first = aus.next_au().await.unwrap().unwrap();
        assert!(first.is_idr);
        assert_eq!(first.nalus.len(), 3);
        let second = aus.next_au().await.unwrap().unwrap();
        assert!(!second.is_idr);
        assert_eq!(second.nalus.len(), 1);
        assert!(aus.next_au().await.unwrap().is_none());

        let _ = std::fs::remove_file(&path);
    }
}

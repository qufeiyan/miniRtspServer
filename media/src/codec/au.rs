use std::{future::Future, io, pin::Pin};

use super::parse::NaluIterator;

/// `NaluSource::next_nalu` 返回的 future。显式别名避免 clippy 的
/// `type_complexity` 警告。
pub type NextNaluFuture<'a> =
    Pin<Box<dyn Future<Output = io::Result<Option<Vec<u8>>>> + Send + 'a>>;

/// 异步 NALU 来源。
///
/// 文件流（`NaluIterator`）每次 `next_nalu` 可能触发块读取，所以 AU 分组
/// 也必须异步；测试里可以直接用一个 `Vec` 的迭代器实现。
pub trait NaluSource: Send {
    fn next_nalu<'a>(&'a mut self) -> NextNaluFuture<'a>;
}

impl NaluSource for NaluIterator {
    fn next_nalu<'a>(&'a mut self) -> NextNaluFuture<'a> {
        Box::pin(async move { NaluIterator::next_nalu(self).await })
    }
}

/// 让 `AuIterator<Box<dyn NaluSource>>` 可以直接使用 trait object：
/// 裸码流文件和 PS 解复用只在构造时不同，AU 分组逻辑完全一致。
impl NaluSource for Box<dyn NaluSource> {
    fn next_nalu<'a>(&'a mut self) -> NextNaluFuture<'a> {
        (**self).next_nalu()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
}

/// 解码顺序上属于同一幅图像(一帧)的一组 NAL 单元.
///
/// SPS/PPS/SEI 等非 VCL NAL 属于它后面的那一帧, 因此也会出现在同一个 AU 里.
#[derive(Debug, Clone, Default)]
pub struct AccessUnit {
    pub nalus: Vec<Vec<u8>>,
    /// 是否是 IDR 图像: 可以安全地作为解码起点(closed GOP).
    pub is_idr: bool,
    /// 是否是 IRAP. H.265 包含 BLA(16-18) / CRA(21), H.264 与 IDR 相同.
    pub is_irap: bool,
}

impl AccessUnit {
    pub fn is_empty(&self) -> bool {
        self.nalus.is_empty()
    }
}

/// 参数集种类. 缓存时按种类覆盖, 保证用的是最新一份.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParamKind {
    Vps,
    Sps,
    Pps,
}

#[derive(Debug, Default)]
struct ParamSetCache {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl ParamSetCache {
    fn update(&mut self, kind: ParamKind, nalu: &[u8]) {
        let slot = match kind {
            ParamKind::Vps => &mut self.vps,
            ParamKind::Sps => &mut self.sps,
            ParamKind::Pps => &mut self.pps,
        };
        *slot = Some(nalu.to_vec());
    }

    fn get(&self, kind: ParamKind) -> Option<&Vec<u8>> {
        match kind {
            ParamKind::Vps => self.vps.as_ref(),
            ParamKind::Sps => self.sps.as_ref(),
            ParamKind::Pps => self.pps.as_ref(),
        }
    }
}

impl Codec {
    /// NAL 单元类型. 空 NAL 返回 0xFF(两种编码的合法类型都小于它).
    fn nalu_type(self, nalu: &[u8]) -> u8 {
        if nalu.is_empty() {
            return 0xFF;
        }
        match self {
            Codec::H264 => nalu[0] & 0x1F,
            Codec::H265 => (nalu[0] & 0x7E) >> 1,
        }
    }

    /// 是否为承载图像数据的 VCL NAL.
    fn is_vcl(self, nalu: &[u8]) -> bool {
        match self {
            Codec::H264 => matches!(self.nalu_type(nalu), 1 | 5),
            // H.265 的 VCL NAL 类型是 0..=31
            Codec::H265 => self.nalu_type(nalu) <= 31,
        }
    }

    /// 是否是一幅图像的第一个 slice.
    fn is_first_slice(self, nalu: &[u8]) -> bool {
        match self {
            // first_mb_in_slice(ue) == 0 编码后第一个 bit 为 1
            Codec::H264 => nalu.len() > 1 && (nalu[1] & 0x80) != 0,
            // first_slice_segment_in_pic_flag 是 slice segment header 的第一个 bit
            Codec::H265 => nalu.len() > 2 && (nalu[2] & 0x80) != 0,
        }
    }

    /// 是否 IDR 图像(closed GOP, 可以安全地作为解码起点).
    pub fn is_idr_nalu(self, nalu: &[u8]) -> bool {
        match self {
            Codec::H264 => self.nalu_type(nalu) == 5,
            // 19 = IDR_W_RADL, 20 = IDR_N_LP
            Codec::H265 => matches!(self.nalu_type(nalu), 19 | 20),
        }
    }

    /// 是否 IRAP. H.265 的 BLA/CRA 也是 IRAP, 但不是 IDR.
    pub fn is_irap_nalu(self, nalu: &[u8]) -> bool {
        match self {
            Codec::H264 => self.nalu_type(nalu) == 5,
            Codec::H265 => (16..=23).contains(&self.nalu_type(nalu)),
        }
    }

    /// 是否是访问单元分隔符(AUD). AUD 必须是 AU 的第一个 NAL,
    /// 补参数集时要插在它后面.
    fn is_aud(self, nalu: &[u8]) -> bool {
        match self {
            Codec::H264 => self.nalu_type(nalu) == 9,
            Codec::H265 => self.nalu_type(nalu) == 35,
        }
    }

    /// H.265 的 suffix SEI(type 40) 属于当前 AU, 而不是下一帧.
    fn is_suffix_sei(self, nalu: &[u8]) -> bool {
        match self {
            Codec::H264 => false,
            Codec::H265 => self.nalu_type(nalu) == 40,
        }
    }

    /// 参数集种类; 不是参数集返回 None.
    fn param_kind(self, nalu: &[u8]) -> Option<ParamKind> {
        match self {
            Codec::H264 => match self.nalu_type(nalu) {
                7 => Some(ParamKind::Sps),
                8 => Some(ParamKind::Pps),
                _ => None,
            },
            Codec::H265 => match self.nalu_type(nalu) {
                32 => Some(ParamKind::Vps),
                33 => Some(ParamKind::Sps),
                34 => Some(ParamKind::Pps),
                _ => None,
            },
        }
    }

    /// IDR 必须携带的参数集(按发送顺序).
    fn required_params(self) -> &'static [ParamKind] {
        match self {
            Codec::H264 => &[ParamKind::Sps, ParamKind::Pps],
            Codec::H265 => &[ParamKind::Vps, ParamKind::Sps, ParamKind::Pps],
        }
    }
}

/// 把 NALU 流按 access unit 分组.
///
/// 边界规则: 遇到"一幅图像的第一个 slice"时, 上一个 AU 结束.
/// 裸 Annex-B 码流没有帧结束标志, 这是规范推荐的 AU 检测方式.
pub struct AuIterator<I> {
    inner: I,
    codec: Codec,
    /// 属于下一个 AU 的非 VCL NAL (SPS/PPS/SEI/AUD)
    pending_nvcl: Vec<Vec<u8>>,
    /// 正在组装的 AU
    current: Option<AccessUnit>,
    /// 最近见过的参数集.
    ///
    /// 起播时如果跳过 GOP 中间的部分, sink 看不到被跳过的参数集,
    /// 由迭代器在 IDR 缺少带内参数集时补齐.
    params: ParamSetCache,
}

impl<I> AuIterator<I>
where
    I: NaluSource,
{
    pub fn new(inner: I, codec: Codec) -> Self {
        Self {
            inner,
            codec,
            pending_nvcl: Vec::new(),
            current: None,
            params: ParamSetCache::default(),
        }
    }

    /// 用第一个 slice 创建一个新 AU.
    fn start_au(&mut self, first_slice: Vec<u8>) -> AccessUnit {
        let is_idr = self.codec.is_idr_nalu(&first_slice);
        let is_irap = self.codec.is_irap_nalu(&first_slice);
        let mut au = AccessUnit {
            nalus: std::mem::take(&mut self.pending_nvcl),
            is_idr,
            is_irap,
        };
        au.nalus.push(first_slice);

        // IDR 自包含: 带内没有参数集时, 补上最近缓存的一份.
        // 只有"一个参数集都没有"时才补, 避免打乱已有的 SPS/PPS 顺序.
        if is_idr && !au.nalus.iter().any(|n| self.codec.param_kind(n).is_some()) {
            let mut prefix: Vec<Vec<u8>> = Vec::new();
            for kind in self.codec.required_params() {
                if let Some(param) = self.params.get(*kind) {
                    prefix.push(param.clone());
                }
            }
            // 如果 AU 以 AUD 开头, 参数集必须插在 AUD 之后
            let insert_at = au
                .nalus
                .iter()
                .position(|n| !self.codec.is_aud(n))
                .unwrap_or(au.nalus.len());
            au.nalus.splice(insert_at..insert_at, prefix);
        }
        au
    }
}

impl<I> AuIterator<I>
where
    I: NaluSource,
{
    /// 读下一个 AU。流结束返回 `Ok(None)`，底层读取失败返回 `Err`。
    pub async fn next_au(&mut self) -> io::Result<Option<AccessUnit>> {
        loop {
            let nalu = match self.inner.next_nalu().await? {
                Some(nalu) => nalu,
                // 流结束: 最后一个 AU 在这里吐出
                None => return Ok(self.current.take()),
            };

            if nalu.is_empty() {
                continue;
            }

            if let Some(kind) = self.codec.param_kind(&nalu) {
                self.params.update(kind, &nalu);
            }

            if self.codec.is_vcl(&nalu) {
                if self.codec.is_first_slice(&nalu) {
                    let au = self.start_au(nalu);
                    // 上一个 AU 到此结束
                    if let Some(prev) = self.current.replace(au) {
                        return Ok(Some(prev));
                    }
                } else if let Some(au) = self.current.as_mut() {
                    // 同一帧的后续 slice
                    au.nalus.push(nalu);
                } else {
                    // 防御: 没有首 slice 的孤立 VCL, 按新 AU 处理
                    let au = self.start_au(nalu);
                    self.current = Some(au);
                }
            } else if self.codec.is_suffix_sei(&nalu) && self.current.is_some() {
                self.current.as_mut().unwrap().nalus.push(nalu);
            } else {
                // SPS/PPS/SEI/AUD 等, 属于下一个 AU
                self.pending_nvcl.push(nalu);
            }
        }
    }

    /// 跳到第一个 IDR，返回该 AU 和跳过的 AU 数。
    ///
    /// 新客户端必须从 IDR 开始，否则缺参考帧无法解码。文件在 `max_skip`
    /// 个 AU 内没有 IDR 时返回 `None`，迭代器停在已消费 `max_skip` 个 AU
    /// 的位置，调用方可以从那里继续。
    pub async fn skip_to_first_idr(
        &mut self,
        max_skip: u32,
    ) -> io::Result<(Option<AccessUnit>, u32)> {
        let mut skipped = 0;
        while let Some(au) = self.next_au().await? {
            if au.is_idr {
                return Ok((Some(au), skipped));
            }
            skipped += 1;
            if skipped >= max_skip {
                break;
            }
        }
        Ok((None, skipped))
    }
}

/// 文件 NALU 流对应的 AU 迭代器
pub type FileAuIterator = AuIterator<NaluIterator>;

/// 起播找 IDR 时最多跳过的 AU 数（25fps 下约 40 秒）。
pub const MAX_START_SKIP_AUS: u32 = 1000;

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用内存 NALU 源。
    impl NaluSource for std::vec::IntoIter<Vec<u8>> {
        fn next_nalu<'a>(&'a mut self) -> NextNaluFuture<'a> {
            Box::pin(async move { Ok(Iterator::next(self)) })
        }
    }

    fn h264(nalu_type: u8, first_slice: bool) -> Vec<u8> {
        vec![
            (3 << 5) | nalu_type,
            if first_slice { 0x80 } else { 0x00 },
            nalu_type,
        ]
    }

    fn h265(nalu_type: u8, first_slice: bool) -> Vec<u8> {
        vec![
            (nalu_type << 1) & 0x7E,
            0x01,
            if first_slice { 0x80 } else { 0x00 },
        ]
    }

    #[tokio::test]
    async fn h264_groups_parameter_sets_and_multi_slice() {
        let stream = vec![
            h264(7, false),  // SPS
            h264(8, false),  // PPS
            h264(6, false),  // SEI
            h264(5, true),   // IDR 第一片
            h264(5, false),  // IDR 第二片
            h264(1, true),   // P 第一片
            h264(1, false),  // P 第二片
        ];

        let mut iter = AuIterator::new(stream.into_iter(), Codec::H264);

        let au1 = iter.next_au().await.unwrap().unwrap();
        assert_eq!(au1.nalus.len(), 5);
        assert_eq!(au1.nalus[0][0] & 0x1F, 7);
        assert_eq!(au1.nalus[3][0] & 0x1F, 5);
        assert_eq!(au1.nalus[4][0] & 0x1F, 5);
        assert!(au1.is_idr);
        assert!(au1.is_irap);

        let au2 = iter.next_au().await.unwrap().unwrap();
        assert_eq!(au2.nalus.len(), 2);
        assert_eq!(au2.nalus[0][0] & 0x1F, 1);
        assert!(!au2.is_idr);
        assert!(!au2.is_irap);

        assert!(iter.next_au().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn h265_groups_parameter_sets() {
        let stream = vec![
            h265(32, false), // VPS
            h265(33, false), // SPS
            h265(34, false), // PPS
            h265(39, false), // prefix SEI
            h265(19, true),  // IDR 第一片
            h265(1, true),   // P 第一片
        ];

        let mut iter = AuIterator::new(stream.into_iter(), Codec::H265);

        let au1 = iter.next_au().await.unwrap().unwrap();
        assert_eq!(au1.nalus.len(), 5);
        assert_eq!((au1.nalus[0][0] & 0x7E) >> 1, 32);
        assert_eq!((au1.nalus[4][0] & 0x7E) >> 1, 19);
        assert!(au1.is_idr);

        let au2 = iter.next_au().await.unwrap().unwrap();
        assert_eq!(au2.nalus.len(), 1);
        assert_eq!((au2.nalus[0][0] & 0x7E) >> 1, 1);
        assert!(!au2.is_idr);

        assert!(iter.next_au().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn h265_irap_is_not_necessarily_idr() {
        let stream = vec![
            h265(21, true), // CRA: IRAP, 但不是 IDR
            h265(1, true),
        ];

        let mut iter = AuIterator::new(stream.into_iter(), Codec::H265);
        let au1 = iter.next_au().await.unwrap().unwrap();
        assert!(au1.is_irap);
        assert!(!au1.is_idr);
    }

    #[tokio::test]
    async fn h265_suffix_sei_stays_in_current_au() {
        let stream = vec![
            h265(19, true),  // IDR
            h265(40, false), // suffix SEI
            h265(1, true),   // 下一帧
        ];

        let mut iter = AuIterator::new(stream.into_iter(), Codec::H265);

        let au1 = iter.next_au().await.unwrap().unwrap();
        assert_eq!(au1.nalus.len(), 2);
        assert_eq!((au1.nalus[1][0] & 0x7E) >> 1, 40);

        let au2 = iter.next_au().await.unwrap().unwrap();
        assert_eq!(au2.nalus.len(), 1);
    }

    #[tokio::test]
    async fn idr_without_inband_params_gets_cached_params() {
        let stream = vec![
            h264(7, false), // SPS
            h264(8, false), // PPS
            h264(5, true),  // IDR 1
            h264(1, true),  // P
            h264(9, false), // AUD
            h264(5, true),  // IDR 2: 带内没有参数集
        ];

        let mut iter = AuIterator::new(stream.into_iter(), Codec::H264);

        assert_eq!(iter.next_au().await.unwrap().unwrap().nalus.len(), 3);

        let au2 = iter.next_au().await.unwrap().unwrap();
        assert_eq!(au2.nalus.len(), 1);
        assert!(!au2.is_idr);

        let au3 = iter.next_au().await.unwrap().unwrap();
        assert!(au3.is_idr);
        // AUD 保持在第一个, 参数集补在它后面
        assert_eq!(au3.nalus.len(), 4);
        assert_eq!(au3.nalus[0][0] & 0x1F, 9);
        assert_eq!(au3.nalus[1][0] & 0x1F, 7);
        assert_eq!(au3.nalus[2][0] & 0x1F, 8);
        assert_eq!(au3.nalus[3][0] & 0x1F, 5);

        assert!(iter.next_au().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn h265_idr_gets_latest_vps_sps_pps() {
        // 用最后一个字节区分新旧两套参数集
        let with_id = |nalu_type: u8, first_slice: bool, id: u8| {
            let mut nalu = h265(nalu_type, first_slice);
            nalu.push(id);
            nalu
        };
        let stream = vec![
            with_id(32, false, 1), // VPS 1
            with_id(33, false, 1), // SPS 1
            with_id(34, false, 1), // PPS 1
            with_id(19, true, 0),  // IDR 1
            with_id(1, true, 0),   // P
            with_id(32, false, 2), // VPS 2
            with_id(33, false, 2), // SPS 2
            with_id(34, false, 2), // PPS 2
            with_id(1, true, 0),   // P
            with_id(20, true, 0),  // IDR 2: 带内没有参数集
        ];

        let mut iter = AuIterator::new(stream.into_iter(), Codec::H265);
        let mut last = None;
        while let Some(au) = iter.next_au().await.unwrap() {
            if au.is_idr {
                last = Some(au);
            }
        }

        let au = last.unwrap();
        assert_eq!(au.nalus.len(), 4); // VPS + SPS + PPS + IDR
        assert_eq!((au.nalus[0][0] & 0x7E) >> 1, 32);
        assert_eq!((au.nalus[1][0] & 0x7E) >> 1, 33);
        assert_eq!((au.nalus[2][0] & 0x7E) >> 1, 34);
        assert_eq!((au.nalus[3][0] & 0x7E) >> 1, 20);
        // 补的是第二套参数集, 不是第一套
        assert_eq!(au.nalus[0].last(), Some(&2));
        assert_eq!(au.nalus[1].last(), Some(&2));
        assert_eq!(au.nalus[2].last(), Some(&2));
    }

    #[tokio::test]
    async fn empty_nalus_are_skipped() {
        let stream = vec![vec![], h264(1, true), vec![]];
        let mut iter = AuIterator::new(stream.into_iter(), Codec::H264);

        assert_eq!(iter.next_au().await.unwrap().unwrap().nalus.len(), 1);
        assert!(iter.next_au().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn skip_to_first_idr_returns_the_idr_and_count() {
        let stream = vec![
            h264(1, true), // P
            h264(1, true), // P
            h264(5, true), // IDR
            h264(1, true), // P
        ];
        let mut iter = AuIterator::new(stream.into_iter(), Codec::H264);

        let (first, skipped) = iter.skip_to_first_idr(100).await.unwrap();
        assert_eq!(skipped, 2);
        assert!(first.unwrap().is_idr);
        // IDR 之后的 AU 还能继续读
        assert!(!iter.next_au().await.unwrap().unwrap().is_idr);
    }

    #[tokio::test]
    async fn skip_to_first_idr_stops_at_limit() {
        let stream = vec![
            h264(1, true),
            h264(1, true),
            h264(1, true),
            h264(5, true),
        ];
        let mut iter = AuIterator::new(stream.into_iter(), Codec::H264);

        let (first, skipped) = iter.skip_to_first_idr(2).await.unwrap();
        assert!(first.is_none());
        assert_eq!(skipped, 2);
        // 停在第三个 AU（还没到 IDR）
        assert!(!iter.next_au().await.unwrap().unwrap().is_idr);
    }
}

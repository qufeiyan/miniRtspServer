//! H.264 / H.265 SPS 解析。
//!
//! 只取三类信息：
//! - H.264 的 `profile_idc` / `level_idc`；
//! - H.265 的 `general_profile_idc` / `general_tier_flag` / `general_level_idc`；
//! - VUI timing info 给出的真实帧率。
//!
//! 分辨率、参考帧等字段不保存；scaling list、short-term RPS 只按语法跳过。

use std::time::Duration;

/// 有理帧率，例如 `25/1`、`30000/1001`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRate {
    pub num: u32,
    pub den: u32,
}

impl FrameRate {
    /// 构造并约分；拒绝 0 和超出 1..=120 fps 的异常值。
    pub fn new(num: u32, den: u32) -> Option<Self> {
        if num == 0 || den == 0 {
            return None;
        }
        let divisor = gcd(num, den);
        let (num, den) = (num / divisor, den / divisor);
        if num < den || num > den.saturating_mul(120) {
            return None;
        }
        Some(Self { num, den })
    }

    pub fn fps(self) -> f64 {
        self.num as f64 / self.den as f64
    }

    /// 一帧的播放时长。
    pub fn duration(self) -> Duration {
        Duration::from_secs_f64(self.den as f64 / self.num as f64)
    }

    /// 一帧对应的 RTP 时间戳增量（四舍五入）。
    pub fn ticks(self, clock_rate: u32) -> u32 {
        let value = clock_rate as u64 * self.den as u64;
        ((value + self.num as u64 / 2) / self.num as u64) as u32
    }
}

impl Default for FrameRate {
    fn default() -> Self {
        Self { num: 25, den: 1 }
    }
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H264SpsInfo {
    pub profile_idc: u8,
    pub level_idc: u8,
    pub fps: Option<FrameRate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H265SpsInfo {
    pub profile_idc: u8,
    pub tier_flag: bool,
    pub level_idc: u8,
    pub fps: Option<FrameRate>,
}

/// 解析 H.264 SPS（包含 1 字节 NAL header）。
pub fn parse_h264_sps(nalu: &[u8]) -> Option<H264SpsInfo> {
    if nalu.len() < 4 {
        return None;
    }
    let profile_idc = nalu[1];
    let level_idc = nalu[3];
    let fps = parse_h264_fps(&rbsp(&nalu[1..]));
    Some(H264SpsInfo {
        profile_idc,
        level_idc,
        fps,
    })
}

/// 解析 H.265 SPS（包含 2 字节 NAL header）。
pub fn parse_h265_sps(nalu: &[u8]) -> Option<H265SpsInfo> {
    if nalu.len() < 15 {
        return None;
    }
    let rbsp = rbsp(&nalu[2..]);
    // profile_tier_level 的通用部分固定 96 bit，从 RBSP 第 1 字节开始：
    // [1] = profile_space(2) | tier_flag(1) | profile_idc(5)
    // [2..6] = compatibility flags, [6..12] = constraint flags
    // [12] = level_idc
    if rbsp.len() < 13 {
        return None;
    }
    Some(H265SpsInfo {
        profile_idc: rbsp[1] & 0x1F,
        tier_flag: rbsp[1] & 0x20 != 0,
        level_idc: rbsp[12],
        fps: parse_h265_fps(&rbsp),
    })
}

/// 去掉 Annex-B 的防竞争字节 `00 00 03`。
fn rbsp(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &byte in data {
        if zeros >= 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read_bit(&mut self) -> Option<u8> {
        let byte = self.bit / 8;
        if byte >= self.data.len() {
            return None;
        }
        let shift = 7 - (self.bit % 8);
        self.bit += 1;
        Some((self.data[byte] >> shift) & 1)
    }

    fn read_bits(&mut self, count: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | self.read_bit()? as u32;
        }
        Some(value)
    }

    fn skip_bits(&mut self, count: u32) -> Option<()> {
        for _ in 0..count {
            self.read_bit()?;
        }
        Some(())
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = if zeros == 0 {
            0
        } else {
            self.read_bits(zeros)?
        };
        Some(((1u64 << zeros) - 1 + rest as u64) as u32)
    }

    fn read_se(&mut self) -> Option<i32> {
        let value = self.read_ue()?;
        let magnitude = ((value as i64 + 1) / 2) as i32;
        Some(if value & 1 == 1 {
            magnitude
        } else {
            -magnitude
        })
    }
}

fn parse_h264_fps(rbsp: &[u8]) -> Option<FrameRate> {
    const HIGH_PROFILES: &[u8] = &[100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];

    let mut r = BitReader::new(rbsp);
    let profile_idc = r.read_bits(8)? as u8;
    r.skip_bits(8)?; // constraint flags + reserved
    r.skip_bits(8)?; // level_idc
    r.read_ue()?; // seq_parameter_set_id

    if HIGH_PROFILES.contains(&profile_idc) {
        let chroma_format_idc = r.read_ue()?;
        if chroma_format_idc == 3 {
            r.skip_bits(1)?; // separate_colour_plane_flag
        }
        r.read_ue()?; // bit_depth_luma_minus8
        r.read_ue()?; // bit_depth_chroma_minus8
        r.skip_bits(1)?; // qpprime_y_zero_transform_bypass_flag
        if r.read_bit()? == 1 {
            let lists = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..lists {
                if r.read_bit()? == 1 {
                    // 前 6 个是 4x4，其余是 8x8。
                    skip_h264_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    r.read_ue()?; // log2_max_frame_num_minus4
    match r.read_ue()? {
        0 => {
            r.read_ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            r.skip_bits(1)?; // delta_pic_order_always_zero_flag
            r.read_se()?; // offset_for_non_ref_pic
            r.read_se()?; // offset_for_top_to_bottom_field
            let count = r.read_ue()?;
            for _ in 0..count {
                r.read_se()?;
            }
        }
        _ => {}
    }
    r.read_ue()?; // max_num_ref_frames
    r.skip_bits(1)?; // gaps_in_frame_num_value_allowed_flag
    r.read_ue()?; // pic_width_in_mbs_minus1
    r.read_ue()?; // pic_height_in_map_units_minus1
    if r.read_bit()? == 0 {
        r.skip_bits(1)?; // mb_adaptive_frame_field_flag
    }
    r.skip_bits(1)?; // direct_8x8_inference_flag
    if r.read_bit()? == 1 {
        for _ in 0..4 {
            r.read_ue()?; // frame_crop_*_offset
        }
    }

    if r.read_bit()? == 0 {
        return None; // vui_parameters_present_flag
    }

    // VUI，只解析到 timing_info。
    if r.read_bit()? == 1 && r.read_bits(8)? == 255 {
        r.skip_bits(32)?; // sar_width + sar_height
    }
    if r.read_bit()? == 1 {
        r.skip_bits(1)?; // overscan_appropriate_flag
    }
    if r.read_bit()? == 1 {
        r.skip_bits(3)?; // video_format
        r.skip_bits(1)?; // video_full_range_flag
        if r.read_bit()? == 1 {
            r.skip_bits(24)?; // colour_primaries + transfer + matrix
        }
    }
    if r.read_bit()? == 1 {
        r.read_ue()?; // chroma_sample_loc_type_top_field
        r.read_ue()?; // chroma_sample_loc_type_bottom_field
    }
    if r.read_bit()? == 0 {
        return None; // timing_info_present_flag
    }

    let num_units_in_tick = r.read_bits(32)?;
    let time_scale = r.read_bits(32)?;
    // 一帧 = 2 个 tick（top/bottom field）。
    FrameRate::new(time_scale, num_units_in_tick.checked_mul(2)?)
}

fn skip_h264_scaling_list(r: &mut BitReader, size: u32) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = r.read_se()?;
            next_scale = (last_scale + delta + 256) % 256;
        }
        last_scale = if next_scale == 0 {
            last_scale
        } else {
            next_scale
        };
    }
    Some(())
}

fn parse_h265_fps(rbsp: &[u8]) -> Option<FrameRate> {
    let mut r = BitReader::new(rbsp);
    r.skip_bits(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.read_bits(3)? as u8;
    r.skip_bits(1)?; // sps_temporal_id_nesting_flag
    skip_h265_profile_tier_level(&mut r, max_sub_layers_minus1)?;

    r.read_ue()?; // sps_seq_parameter_set_id
    let chroma_format_idc = r.read_ue()?;
    if chroma_format_idc == 3 {
        r.skip_bits(1)?; // separate_colour_plane_flag
    }
    r.read_ue()?; // pic_width_in_luma_samples
    r.read_ue()?; // pic_height_in_luma_samples
    if r.read_bit()? == 1 {
        for _ in 0..4 {
            r.read_ue()?; // conformance_window
        }
    }
    r.read_ue()?; // bit_depth_luma_minus8
    r.read_ue()?; // bit_depth_chroma_minus8
    let log2_max_poc_lsb_minus4 = r.read_ue()?;

    let ordering_all = r.read_bit()?;
    let start = if ordering_all == 1 {
        0
    } else {
        max_sub_layers_minus1 as u32
    };
    for _ in start..=max_sub_layers_minus1 as u32 {
        r.read_ue()?; // sps_max_dec_pic_buffering_minus1
        r.read_ue()?; // sps_max_num_reorder_pics
        r.read_ue()?; // sps_max_latency_increase_plus1
    }

    r.read_ue()?; // log2_min_luma_coding_block_size_minus3
    r.read_ue()?; // log2_diff_max_min_luma_coding_block_size
    r.read_ue()?; // log2_min_luma_transform_block_size_minus2
    r.read_ue()?; // log2_diff_max_min_luma_transform_block_size
    r.read_ue()?; // max_transform_hierarchy_depth_inter
    r.read_ue()?; // max_transform_hierarchy_depth_intra

    if r.read_bit()? == 1 {
        // scaling_list_enabled_flag
        if r.read_bit()? == 1 {
            skip_h265_scaling_list_data(&mut r)?;
        }
    }
    r.skip_bits(1)?; // amp_enabled_flag
    r.skip_bits(1)?; // sample_adaptive_offset_enabled_flag
    if r.read_bit()? == 1 {
        // pcm_enabled_flag
        r.skip_bits(4)?; // pcm_sample_bit_depth_luma_minus1
        r.skip_bits(4)?; // pcm_sample_bit_depth_chroma_minus1
        r.read_ue()?; // log2_min_pcm_luma_coding_block_size_minus3
        r.read_ue()?; // log2_diff_max_min_pcm_luma_coding_block_size
        r.skip_bits(1)?; // pcm_loop_filter_disabled_flag
    }

    let num_short_term_ref_pic_sets = r.read_ue()?;
    let mut num_delta_pocs = Vec::with_capacity(num_short_term_ref_pic_sets as usize);
    for idx in 0..num_short_term_ref_pic_sets as usize {
        skip_h265_st_ref_pic_set(&mut r, idx, &mut num_delta_pocs)?;
    }

    if r.read_bit()? == 1 {
        // long_term_ref_pics_present_flag
        let count = r.read_ue()?;
        for _ in 0..count {
            r.skip_bits(log2_max_poc_lsb_minus4 + 4)?;
            r.skip_bits(1)?;
        }
    }
    r.skip_bits(1)?; // sps_temporal_mvp_enabled_flag
    r.skip_bits(1)?; // strong_intra_smoothing_enabled_flag

    if r.read_bit()? == 0 {
        return None; // vui_parameters_present_flag
    }

    // VUI，只解析到 timing_info。
    if r.read_bit()? == 1 && r.read_bits(8)? == 255 {
        r.skip_bits(32)?; // sar_width + sar_height
    }
    if r.read_bit()? == 1 {
        r.skip_bits(1)?; // overscan_appropriate_flag
    }
    if r.read_bit()? == 1 {
        r.skip_bits(3)?; // video_format
        r.skip_bits(1)?; // video_full_range_flag
        if r.read_bit()? == 1 {
            r.skip_bits(24)?; // colour_primaries + transfer + matrix
        }
    }
    if r.read_bit()? == 1 {
        r.read_ue()?; // chroma_sample_loc_type_top_field
        r.read_ue()?; // chroma_sample_loc_type_bottom_field
    }
    r.skip_bits(1)?; // neutral_chroma_indication_flag
    r.skip_bits(1)?; // field_seq_flag
    r.skip_bits(1)?; // frame_field_info_present_flag
    if r.read_bit()? == 1 {
        for _ in 0..4 {
            r.read_ue()?; // default_display_window
        }
    }
    if r.read_bit()? == 0 {
        return None; // vui_timing_info_present_flag
    }

    let num_units_in_tick = r.read_bits(32)?;
    let time_scale = r.read_bits(32)?;
    // H.265 的 timing info 直接按图像计数，没有 H.264 的 ×2。
    FrameRate::new(time_scale, num_units_in_tick)
}

fn skip_h265_profile_tier_level(r: &mut BitReader, max_sub_layers_minus1: u8) -> Option<()> {
    r.skip_bits(2 + 1 + 5)?; // profile_space + tier_flag + profile_idc
    r.skip_bits(32)?; // general_profile_compatibility_flag
    r.skip_bits(4 + 43 + 1)?; // source flags + reserved + inbld
    r.skip_bits(8)?; // general_level_idc，不受 profilePresentFlag 控制

    let mut profile_present = [false; 8];
    let mut level_present = [false; 8];
    for i in 0..max_sub_layers_minus1 as usize {
        profile_present[i] = r.read_bit()? == 1;
        level_present[i] = r.read_bit()? == 1;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1 as usize..8 {
            r.skip_bits(2)?; // reserved_zero_2bits
        }
    }
    for i in 0..max_sub_layers_minus1 as usize {
        if profile_present[i] {
            r.skip_bits(88)?;
        }
        if level_present[i] {
            r.skip_bits(8)?;
        }
    }
    Some(())
}

fn skip_h265_scaling_list_data(r: &mut BitReader) -> Option<()> {
    for size_id in 0..4u32 {
        let mut matrix_id = 0;
        while matrix_id < 6 {
            if r.read_bit()? == 0 {
                r.read_ue()?; // scaling_list_pred_matrix_id_delta
            } else {
                let coef_num = 64.min(1 << (4 + (size_id << 1)));
                if size_id > 1 {
                    r.read_se()?; // scaling_list_dc_coef_minus8
                }
                for _ in 0..coef_num {
                    r.read_se()?; // scaling_list_delta_coef
                }
            }
            matrix_id += if size_id == 3 { 3 } else { 1 };
        }
    }
    Some(())
}

fn skip_h265_st_ref_pic_set(
    r: &mut BitReader,
    idx: usize,
    num_delta_pocs: &mut Vec<u32>,
) -> Option<()> {
    if idx != 0 && r.read_bit()? == 1 {
        // inter_ref_pic_set_prediction_flag：SPS 里 RefRpsIdx = idx - 1
        let ref_count = *num_delta_pocs.get(idx - 1)?;
        r.skip_bits(1)?; // delta_rps_sign
        r.read_ue()?; // abs_delta_rps_minus1
        let mut count = 0u32;
        for _ in 0..=ref_count {
            if r.read_bit()? == 1 {
                count += 1;
            } else if r.read_bit()? == 1 {
                count += 1; // use_delta_flag
            }
        }
        num_delta_pocs.push(count);
        return Some(());
    }

    let negative = r.read_ue()?;
    let positive = r.read_ue()?;
    for _ in 0..negative {
        r.read_ue()?; // delta_poc_s0_minus1
        r.skip_bits(1)?; // used_by_curr_pic_s0_flag
    }
    for _ in 0..positive {
        r.read_ue()?; // delta_poc_s1_minus1
        r.skip_bits(1)?; // used_by_curr_pic_s1_flag
    }
    num_delta_pocs.push(negative + positive);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(value: &str) -> Vec<u8> {
        value
            .as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn h264_sps_reads_profile_level_and_vui_fps() {
        let sps = hex("6764001facd940f01169b20000030008000003019c1e30632c00");
        let info = parse_h264_sps(&sps).unwrap();
        assert_eq!(info.profile_idc, 100);
        assert_eq!(info.level_idc, 31);

        let fps = info.fps.unwrap();
        assert_eq!((fps.num, fps.den), (103, 4));
        assert!((fps.fps() - 25.75).abs() < 1e-9);
    }

    #[test]
    fn h265_sps_reads_profile_tier_level_and_vui_fps() {
        let sps = hex(
            "42010101600000030090000003000003005aa0078200885964a924cae6dc20000003008000000ce100",
        );
        let info = parse_h265_sps(&sps).unwrap();
        assert_eq!(info.profile_idc, 1);
        assert!(!info.tier_flag);
        assert_eq!(info.level_idc, 90);

        let fps = info.fps.unwrap();
        assert_eq!((fps.num, fps.den), (103, 4));
    }

    #[test]
    fn frame_rate_normalizes_and_computes_ticks() {
        let fps = FrameRate::new(30000, 1001).unwrap();
        assert_eq!((fps.num, fps.den), (30000, 1001));
        assert_eq!(fps.ticks(90000), 3003);
        // Duration 只有纳秒精度，容差放到 1e-9。
        assert!((fps.duration().as_secs_f64() - 1001.0 / 30000.0).abs() < 1e-9);
    }

    #[test]
    fn frame_rate_rejects_bad_values() {
        assert!(FrameRate::new(0, 1).is_none());
        assert!(FrameRate::new(1, 0).is_none());
        assert!(FrameRate::new(1, 2).is_none());
        assert!(FrameRate::new(121, 1).is_none());
    }
}

use super::VideoCodec;

/// Computes strictly monotonic Media Foundation 100-nanosecond (HNS) timestamps driven by
/// real wall-clock intervals instead of fixed synthetic `1/fps` steps.
///
/// Feeding fixed `1/30s` timestamps into a variable-fps idle-skipping desktop stream makes
/// hardware rate control starve low-fps updates (e.g. 8 fps only gets `8/30` of target bitrate).
/// Clamping intervals to `[4 ms, 66.7 ms]` lets mildly variable-fps updates spend a healthy
/// per-frame budget without letting 4-6 fps or post-idle frames multiply per-frame bit allocation
/// by 5-7x and blow past CBR/VBV ceilings on relay links.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) struct WallClockPtsTracker {
    nominal_duration_hns: i64,
    next_pts_hns: i64,
    last_frame_at: Option<std::time::Instant>,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl WallClockPtsTracker {
    pub(crate) const MIN_DELTA_HNS: i64 = 40_000; // 4 ms
    pub(crate) const MAX_DELTA_HNS: i64 = 666_667; // ~66.7 ms (15 fps floor; 2x 30fps frame)

    pub(crate) fn new(max_fps: f32) -> Self {
        let fps = (max_fps.round() as i64).clamp(1, 240);
        let nominal_duration_hns = (10_000_000 / fps).clamp(Self::MIN_DELTA_HNS, Self::MAX_DELTA_HNS);
        Self {
            nominal_duration_hns,
            next_pts_hns: 0,
            last_frame_at: None,
        }
    }

    pub(crate) fn retarget_fps(&mut self, max_fps: f32) {
        let fps = (max_fps.round() as i64).clamp(1, 240);
        self.nominal_duration_hns =
            (10_000_000 / fps).clamp(Self::MIN_DELTA_HNS, Self::MAX_DELTA_HNS);
        self.last_frame_at = None;
    }

    pub(crate) fn next_sample_timing(&mut self, now: std::time::Instant) -> (i64, i64) {
        let duration_hns = match self.last_frame_at {
            None => self.nominal_duration_hns,
            Some(prev) => {
                let elapsed_hns = now
                    .saturating_duration_since(prev)
                    .as_nanos()
                    .saturating_div(100)
                    .min(Self::MAX_DELTA_HNS as u128) as i64;
                elapsed_hns.clamp(Self::MIN_DELTA_HNS, Self::MAX_DELTA_HNS)
            }
        };
        let pts_hns = self.next_pts_hns;
        self.next_pts_hns = self.next_pts_hns.saturating_add(duration_hns);
        self.last_frame_at = Some(now);
        (pts_hns, duration_hns)
    }
}

/// Align a pixel dimension down to an even number (required by YUV420 / H.264 / H.265).
#[inline]
pub(crate) fn align_even(v: u32) -> u32 {
    v & !1
}

/// Split an Annex-B bitstream (`00 00 01` or `00 00 00 01` start codes) into raw NAL payloads.
pub(crate) fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
        }
        i += 1;
    }

    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (_, payload_start) = starts[idx];
        let payload_end = starts
            .get(idx + 1)
            .map(|(next_code, _)| *next_code)
            .unwrap_or(data.len());
        if payload_start < payload_end {
            out.push(&data[payload_start..payload_end]);
        }
    }
    out
}

/// Returns `true` when an H.264 Annex-B packet contains an IDR picture slice (NAL type 5).
pub(crate) fn is_h264_idr_annex_b(data: &[u8]) -> bool {
    split_annex_b_nals(data)
        .into_iter()
        .any(|nal| nal.first().is_some_and(|&hdr| (hdr & 0x1F) == 5))
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AnnexBFrameSummary {
    /// Contains a real random-access IDR/CRA picture slice with non-empty payload bytes.
    pub(crate) has_keyframe_slice: bool,
    /// Contains any VCL picture slice with non-empty payload bytes (rejects 6-byte empty stubs).
    pub(crate) has_vcl_slice: bool,
    /// Complete parameter set block normalized with 4-byte Annex-B start codes
    /// (`VPS+SPS+PPS` for H.265, `SPS+PPS` for H.264).
    pub(crate) param_sets: Option<Vec<u8>>,
    /// Whether this access unit already includes inline parameter sets.
    pub(crate) has_param_sets: bool,
}

#[cfg_attr(
    not(any(target_os = "windows", target_os = "android", test)),
    allow(dead_code)
)]
pub(super) fn push_nal_with_start_code(dst: &mut Vec<u8>, nal_payload: &[u8]) {
    dst.extend_from_slice(&[0, 0, 0, 1]);
    dst.extend_from_slice(nal_payload);
}

#[cfg_attr(
    not(any(target_os = "windows", target_os = "android", test)),
    allow(dead_code)
)]
pub(super) fn unescape_rbsp(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0u8;
    for &b in payload {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
    }
    out
}

#[cfg_attr(
    not(any(target_os = "windows", target_os = "android", test)),
    allow(dead_code)
)]
fn escape_rbsp(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 4);
    let mut zeros = 0u8;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros.saturating_add(1) } else { 0 };
    }
    out
}

#[cfg_attr(
    not(any(target_os = "windows", target_os = "android", test)),
    allow(dead_code)
)]
pub(super) struct HevcBitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

#[cfg_attr(
    not(any(target_os = "windows", target_os = "android", test)),
    allow(dead_code)
)]
impl<'a> HevcBitReader<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub(super) fn read_bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let bit = (byte >> (7 - (self.pos % 8))) & 1;
        self.pos += 1;
        Some(bit as u32)
    }

    pub(super) fn read_bits(&mut self, n: u32) -> Option<u32> {
        let mut val = 0u32;
        for _ in 0..n {
            val = (val << 1) | self.read_bit()?;
        }
        Some(val)
    }

    pub(super) fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 30 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        Some(((1u32 << leading_zeros) - 1) + suffix)
    }
}

#[cfg_attr(
    not(any(target_os = "windows", target_os = "android", test)),
    allow(dead_code)
)]
struct HevcBitWriter {
    bytes: Vec<u8>,
    cur: u8,
    cur_bits: u8,
}

#[cfg_attr(
    not(any(target_os = "windows", target_os = "android", test)),
    allow(dead_code)
)]
impl HevcBitWriter {
    fn with_capacity(cap_bytes: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(cap_bytes),
            cur: 0,
            cur_bits: 0,
        }
    }

    fn write_bit(&mut self, bit: u32) {
        self.cur = (self.cur << 1) | ((bit & 1) as u8);
        self.cur_bits += 1;
        if self.cur_bits == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.cur_bits = 0;
        }
    }

    fn write_bits(&mut self, val: u32, n: u32) {
        for i in (0..n).rev() {
            self.write_bit((val >> i) & 1);
        }
    }

    fn write_ue(&mut self, val: u32) {
        let code_num = (val as u64) + 1;
        let bits = 64 - code_num.leading_zeros();
        let leading_zeros = bits - 1;
        for _ in 0..leading_zeros {
            self.write_bit(0);
        }
        for i in (0..bits).rev() {
            self.write_bit(((code_num >> i) & 1) as u32);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.cur_bits > 0 {
            self.cur <<= 8 - self.cur_bits;
            self.bytes.push(self.cur);
        }
        self.bytes
    }
}

#[cfg_attr(
    not(any(target_os = "windows", target_os = "android", test)),
    allow(dead_code)
)]
fn copy_bits(br: &mut HevcBitReader<'_>, bw: &mut HevcBitWriter, n: u32) -> Option<u32> {
    let v = br.read_bits(n)?;
    bw.write_bits(v, n);
    Some(v)
}

#[cfg_attr(
    not(any(target_os = "windows", target_os = "android", test)),
    allow(dead_code)
)]
fn copy_ue(br: &mut HevcBitReader<'_>, bw: &mut HevcBitWriter) -> Option<u32> {
    let v = br.read_ue()?;
    bw.write_ue(v);
    Some(v)
}

#[cfg_attr(
    not(any(target_os = "windows", target_os = "android", test)),
    allow(dead_code)
)]
fn copy_hevc_ptl(br: &mut HevcBitReader<'_>, bw: &mut HevcBitWriter, max_sub: usize) -> Option<()> {
    // general_profile_space(2) + tier(1) + profile_idc(5) + compat(32) + constraint(48) + level(8) = 96 bits.
    for _ in 0..3 {
        copy_bits(br, bw, 32)?;
    }
    let mut sub_profile = [false; 6];
    let mut sub_level = [false; 6];
    for i in 0..max_sub {
        sub_profile[i] = copy_bits(br, bw, 1)? != 0;
        sub_level[i] = copy_bits(br, bw, 1)? != 0;
    }
    if max_sub > 0 {
        for _ in max_sub..8 {
            copy_bits(br, bw, 2)?;
        }
    }
    for i in 0..max_sub {
        if sub_profile[i] {
            copy_bits(br, bw, 32)?;
            copy_bits(br, bw, 32)?;
            copy_bits(br, bw, 24)?;
        }
        if sub_level[i] {
            copy_bits(br, bw, 8)?;
        }
    }
    Some(())
}

/// Rewrite HEVC VPS (`nal_type == 32`) or SPS (`nal_type == 33`) so `max_num_reorder_pics` and
/// `max_latency_increase_plus1` are `0` while preserving `max_dec_pic_buffering_minus1` and all
/// other fields verbatim.
///
/// Several hardware HEVC encoders (including `Glenfly MFT H.265`) hardcode `max_num_reorder_pics=4`
/// even when configured with `B=0` (`num_positive_pics=0`), forcing compliant decoders such as
/// Android `MediaCodec(video/hevc)` to buffer 4 frames in the DPB before emitting frame #0.
/// Returns `None` when already zero-reorder or when the NAL is not a valid VPS/SPS.
#[cfg_attr(
    not(any(target_os = "windows", target_os = "android", test)),
    allow(dead_code)
)]
pub(crate) fn patch_hevc_nal_zero_reorder(nal: &[u8]) -> Option<Vec<u8>> {
    if nal.len() < 4 {
        return None;
    }
    let nal_type = (nal[0] >> 1) & 0x3F;
    let is_vps = match nal_type {
        32 => true,
        33 => false,
        _ => return None,
    };

    let rbsp = unescape_rbsp(&nal[2..]);
    let last_one_bit = (0..(rbsp.len() * 8))
        .rev()
        .find(|&pos| ((rbsp[pos / 8] >> (7 - (pos % 8))) & 1) != 0)?;

    let mut br = HevcBitReader::new(&rbsp);
    let mut bw = HevcBitWriter::with_capacity(rbsp.len() + 2);

    let max_sub: usize = if is_vps {
        copy_bits(&mut br, &mut bw, 4)?; // vps_video_parameter_set_id
        copy_bits(&mut br, &mut bw, 1)?; // vps_base_layer_internal_flag
        copy_bits(&mut br, &mut bw, 1)?; // vps_base_layer_available_flag
        copy_bits(&mut br, &mut bw, 6)?; // vps_max_layers_minus1
        let ms = copy_bits(&mut br, &mut bw, 3)? as usize;
        if ms > 6 {
            return None;
        }
        copy_bits(&mut br, &mut bw, 1)?; // vps_temporal_id_nesting_flag
        copy_bits(&mut br, &mut bw, 16)?; // vps_reserved_0xffff_16bits
        copy_hevc_ptl(&mut br, &mut bw, ms)?;
        ms
    } else {
        copy_bits(&mut br, &mut bw, 4)?; // sps_video_parameter_set_id
        let ms = copy_bits(&mut br, &mut bw, 3)? as usize;
        if ms > 6 {
            return None;
        }
        copy_bits(&mut br, &mut bw, 1)?; // sps_temporal_id_nesting_flag
        copy_hevc_ptl(&mut br, &mut bw, ms)?;
        copy_ue(&mut br, &mut bw)?; // sps_seq_parameter_set_id
        let chroma = copy_ue(&mut br, &mut bw)?;
        if chroma > 3 {
            return None;
        }
        if chroma == 3 {
            copy_bits(&mut br, &mut bw, 1)?; // separate_colour_plane_flag
        }
        copy_ue(&mut br, &mut bw)?; // pic_width_in_luma_samples
        copy_ue(&mut br, &mut bw)?; // pic_height_in_luma_samples
        let conf = copy_bits(&mut br, &mut bw, 1)?;
        if conf == 1 {
            for _ in 0..4 {
                copy_ue(&mut br, &mut bw)?;
            }
        }
        copy_ue(&mut br, &mut bw)?; // bit_depth_luma_minus8
        copy_ue(&mut br, &mut bw)?; // bit_depth_chroma_minus8
        copy_ue(&mut br, &mut bw)?; // log2_max_pic_order_cnt_lsb_minus4
        ms
    };

    let sub_ord = copy_bits(&mut br, &mut bw, 1)?;
    let start = if sub_ord == 1 { 0 } else { max_sub };
    let mut changed = false;
    for _ in start..=max_sub {
        let max_dec = br.read_ue()?;
        let max_reorder = br.read_ue()?;
        let max_latency = br.read_ue()?;
        if max_reorder != 0 || max_latency != 0 {
            changed = true;
        }
        bw.write_ue(max_dec);
        bw.write_ue(0);
        bw.write_ue(0);
    }
    if !changed || br.pos > last_one_bit {
        return None;
    }

    while br.pos <= last_one_bit {
        bw.write_bit(br.read_bit()?);
    }
    let escaped = escape_rbsp(&bw.finish());
    let mut out = Vec::with_capacity(2 + escaped.len());
    out.extend_from_slice(&nal[..2]);
    out.extend_from_slice(&escaped);
    Some(out)
}

/// Rewrite any HEVC VPS/SPS NALs inside an Annex-B access unit to declare zero picture reordering.
/// Returns `None` when no NAL needed modification (zero allocations on clean encoders).
#[cfg_attr(
    not(any(target_os = "windows", target_os = "android", test)),
    allow(dead_code)
)]
pub(crate) fn patch_hevc_annex_b_zero_reorder(data: &[u8]) -> Option<Vec<u8>> {
    let nals = split_annex_b_nals(data);
    let mut patched: Vec<Option<Vec<u8>>> = Vec::with_capacity(nals.len());
    let mut any_changed = false;
    for nal in &nals {
        let p = patch_hevc_nal_zero_reorder(nal);
        if p.is_some() {
            any_changed = true;
        }
        patched.push(p);
    }
    if !any_changed {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    for (orig, rep) in nals.into_iter().zip(patched) {
        match rep {
            Some(buf) => push_nal_with_start_code(&mut out, &buf),
            None => push_nal_with_start_code(&mut out, orig),
        }
    }
    Some(out)
}

/// Inspect an H.264 or H.265 Annex-B access unit for real VCL slices, keyframes, and parameter sets.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn inspect_annex_b(codec: VideoCodec, data: &[u8]) -> AnnexBFrameSummary {
    let mut summary = AnnexBFrameSummary::default();
    match codec {
        VideoCodec::H264 => {
            let mut sps: Option<&[u8]> = None;
            let mut pps: Option<&[u8]> = None;
            for nal in split_annex_b_nals(data) {
                let Some(&hdr) = nal.first() else {
                    continue;
                };
                match hdr & 0x1F {
                    1..=4 if nal.len() > 1 => summary.has_vcl_slice = true,
                    5 if nal.len() > 1 => {
                        summary.has_vcl_slice = true;
                        summary.has_keyframe_slice = true;
                    }
                    7 if nal.len() > 1 => sps = Some(nal),
                    8 if nal.len() > 1 => pps = Some(nal),
                    _ => {}
                }
            }
            if let (Some(s), Some(p)) = (sps, pps) {
                let mut block = Vec::with_capacity(8 + s.len() + p.len());
                push_nal_with_start_code(&mut block, s);
                push_nal_with_start_code(&mut block, p);
                summary.param_sets = Some(block);
                summary.has_param_sets = true;
            }
        }
        VideoCodec::H265 => {
            let mut vps: Option<&[u8]> = None;
            let mut sps: Option<&[u8]> = None;
            let mut pps: Option<&[u8]> = None;
            for nal in split_annex_b_nals(data) {
                if nal.len() < 2 {
                    continue;
                }
                let nal_type = (nal[0] >> 1) & 0x3F;
                match nal_type {
                    0..=9 | 16..=18 if nal.len() > 2 => summary.has_vcl_slice = true,
                    19..=21 if nal.len() > 2 => {
                        summary.has_vcl_slice = true;
                        summary.has_keyframe_slice = true;
                    }
                    32 if nal.len() > 2 => vps = Some(nal),
                    33 if nal.len() > 2 => sps = Some(nal),
                    34 if nal.len() > 2 => pps = Some(nal),
                    _ => {}
                }
            }
            if let (Some(v), Some(s), Some(p)) = (vps, sps, pps) {
                let mut block = Vec::with_capacity(12 + v.len() + s.len() + p.len());
                push_nal_with_start_code(&mut block, v);
                push_nal_with_start_code(&mut block, s);
                push_nal_with_start_code(&mut block, p);
                summary.param_sets = Some(block);
                summary.has_param_sets = true;
            }
        }
    }
    summary
}

/// Caches parameter sets (`VPS+SPS+PPS` for H.265, `SPS+PPS` for H.264) emitted on frame #0 and
/// prepends them onto subsequent keyframes that omit inline parameter sets (e.g. hardware MFTs
/// like Glenfly H.265 that only emit VPS/SPS/PPS once per session).
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Debug, Default, Clone)]
pub(crate) struct AnnexBParamSetInjector {
    cached_param_sets: Option<Vec<u8>>,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl AnnexBParamSetInjector {
    #[cfg(any(feature = "host", test))]
    pub(crate) fn has_cached_param_sets(&self) -> bool {
        self.cached_param_sets.is_some()
    }

    pub(crate) fn cached_param_sets_len(&self) -> usize {
        self.cached_param_sets.as_ref().map_or(0, Vec::len)
    }

    /// Analyze an encoded Annex-B packet, update cached parameter sets, compute authoritative
    /// keyframe status (`CleanPoint` combined with real Annex-B NAL inspection), and prepend
    /// cached parameter sets onto keyframes that lack them.
    pub(crate) fn process_packet(
        &mut self,
        codec: VideoCodec,
        clean_point: bool,
        mut data: Vec<u8>,
    ) -> (Vec<u8>, bool, AnnexBFrameSummary) {
        let mut summary = inspect_annex_b(codec, &data);
        if codec == VideoCodec::H265
            && summary.has_param_sets
            && let Some(patched) = patch_hevc_annex_b_zero_reorder(&data)
        {
            data = patched;
            summary = inspect_annex_b(codec, &data);
        }
        if let Some(ref ps) = summary.param_sets {
            self.cached_param_sets = Some(ps.clone());
        }
        // Only treat `clean_point` as a keyframe when a real non-empty VCL slice is present,
        // and always trust Annex-B IDR/CRA slices even when drivers write `CleanPoint = 0`.
        let is_keyframe = summary.has_keyframe_slice || (clean_point && summary.has_vcl_slice);
        if is_keyframe
            && !summary.has_param_sets
            && let Some(ref ps) = self.cached_param_sets
        {
            let mut combined = Vec::with_capacity(ps.len() + data.len());
            combined.extend_from_slice(ps);
            combined.extend_from_slice(&data);
            return (combined, true, summary);
        }
        (data, is_keyframe, summary)
    }
}

/// Compute a safe caller-allocated MF encoder output buffer size when the MFT does not provide
/// its own output samples (`provides_samples == false`). Scales generously with resolution
/// (2 MB floor, ~4 MB for 1080p, 16 MB ceiling) so complex 1.3+ MB IDRs never hit `BUFFERTOOSMALL`.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn recommended_mf_output_buf_size(reported_cb_size: u32, width: u32, height: u32) -> u32 {
    let scaled = width
        .saturating_mul(height)
        .saturating_mul(2)
        .clamp(2 * 1024 * 1024, 16 * 1024 * 1024);
    reported_cb_size.max(scaled)
}

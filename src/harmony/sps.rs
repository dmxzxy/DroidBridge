//! 从 H.264 的参数集（SPS）里读出画面尺寸

/// 参数集包（Annex-B，可以同时含 SPS 和 PPS）里 SPS 描述的画面尺寸
pub(crate) fn size(config: &[u8]) -> Option<(u32, u32)> {
    let sps = nal(config, 7)?;
    let mut b = Bits { b: sps.get(1..)?, pos: 0 };
    let profile_idc = b.bits(8)?;
    let _constraint_flags = b.bits(8)?;
    let _level_idc = b.bits(8)?;
    let _seq_parameter_set_id = b.ue()?;
    let high_profile = matches!(profile_idc, 44 | 83 | 86 | 100 | 110 | 118 | 122 | 128 | 134 | 135 | 138 | 139 | 244);
    let chroma_format = if high_profile {
        let chroma = b.ue()?;
        if chroma == 3 && b.bit()? != 1 {
            return None;
        }
        chroma
    } else {
        1
    };
    let _bit_depth_luma = b.ue()?;
    let _bit_depth_chroma = b.ue()?;
    let _qpprime_bypass = b.bit()?;
    if b.bit()? == 1 {
        for i in 0..if chroma_format == 3 { 12 } else { 8 } {
            if b.bit()? == 1 {
                skip_scaling_list(&mut b, if i < 6 { 16 } else { 64 })?;
            }
        }
    }
    let _log2_max_frame_num = b.ue()?;
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        1 => {
            if b.bit()? != 1 {
                return None;
            }
            b.se()?;
            b.se()?;
            for _ in 0..b.ue()? {
                if b.bit()? != 1 {
                    return None;
                }
            }
        }
        _ => {}
    }
    let _max_num_ref_frames = b.ue()?;
    let _gaps_allowed = b.bit()?;
    let width_mbs = b.ue()? + 1;
    let height_units = b.ue()? + 1;
    let frame_mbs_only = b.bit()?;
    if frame_mbs_only == 0 {
        b.bit()?;
    }
    b.bit()?;
    let (mut left, mut right, mut top, mut bottom) = (0, 0, 0, 0);
    if b.bit()? == 1 {
        left = b.ue()?;
        right = b.ue()?;
        top = b.ue()?;
        bottom = b.ue()?;
    }
    let (sub_width, sub_height) = match chroma_format {
        0 => (1, 1),
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let frames = 2 - frame_mbs_only;
    let width = 16 * width_mbs - sub_width * (left + right);
    let height = 16 * frames * height_units - sub_height * frames * (top + bottom);
    (width > 0 && height > 0).then_some((width, height))
}

/// 找到第一个指定类型的 NAL 单元（从 NAL 头字节开始，到下一个起始码为止）
fn nal<'a>(stream: &'a [u8], kind: u8) -> Option<&'a [u8]> {
    let mut i = 0;
    while i + 3 < stream.len() {
        let start = if stream[i..i + 4] == [0, 0, 0, 1] { Some(i + 4) } else if stream[i..i + 3] == [0, 0, 1] { Some(i + 3) } else { None };
        if let Some(start) = start {
            let mut end = start;
            while end + 3 < stream.len() && stream[end..end + 3] != [0, 0, 1] {
                end += 1;
            }
            if stream[start] & 0x1f == kind {
                return Some(&stream[start..end]);
            }
            i = end;
        } else {
            i += 1;
        }
    }
    None
}

/// 跳过量化矩阵（尺寸不影响后面的字段位置之外的含义）
fn skip_scaling_list(b: &mut Bits, size: usize) -> Option<()> {
    let (mut last_scale, mut next_scale) = (8i32, 8i32);
    for _ in 0..size {
        if next_scale != 0 {
            next_scale = (last_scale + b.se()? + 256) % 256;
        }
        last_scale = if next_scale == 0 { last_scale } else { next_scale };
    }
    Some(())
}

/// 按位读取器
struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.b.get(self.pos / 8)?;
        let v = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(v))
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        (0..n).try_fold(0u32, |acc, _| Some((acc << 1) | self.bit()?))
    }

    /// 无符号指数哥伦布码
    fn ue(&mut self) -> Option<u32> {
        let zeros = (0..32).find(|_| self.bit() == Some(1))?;
        Some((1 << zeros) - 1 + self.bits(zeros)?)
    }

    /// 有符号指数哥伦布码
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as i32;
        Some(if k % 2 == 0 { -(k / 2) } else { (k + 1) / 2 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 华为 Mate 60（1216×2688）上采集库送出的参数集：SPS + PPS
    const MATE60: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x34, 0xac, 0xb7, 0x02, 0x60, 0x0a, 0x89, 0x35, 0x01, 0x0d, 0x05, 0x07, 0x84, 0x02, 0x17, 0x00, 0x00,
        0x00, 0x01, 0x68, 0xee, 0x33, 0xc8, 0xf0,
    ];

    #[test]
    fn reads_size_from_real_parameter_sets() {
        assert_eq!(size(MATE60), Some((1216, 2688)));
        // 只有 PPS 时读不出尺寸
        assert_eq!(size(&MATE60[22..]), None);
    }

    #[test]
    fn three_byte_start_codes() {
        // 同一个 SPS，换成 3 字节的起始码
        let mut s = MATE60[..22].to_vec();
        s.remove(0);
        assert_eq!(size(&s), Some((1216, 2688)));
        assert_eq!(nal(&s, 8), None);
    }
}

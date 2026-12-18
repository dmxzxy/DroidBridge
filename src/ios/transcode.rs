//! Pure-Rust on-demand HEVC (H.265) → H.264 Annex-B transcoder for iOS `DisplayService`.
//!
//! Used only when a viewer's browser/OS lacks HEVC WebCodecs support (e.g. Windows without the
//! Microsoft Store HEVC Video Extension) or when `DROIDBRIDGE_IOS_HEVC_TRANSCODE=1` is set.
//! HEVC-capable browsers keep zero-overhead raw HEVC passthrough.
//!
//! Pipeline architecture:
//! - Thread 1 (`ios-hevc-dec`): decodes HEVC Annex-B frames via `rusty_h265` and normalizes
//!   output to even-dimension 8-bit I420 (handling 10-bit HDR narrowing and odd crops safely).
//! - Thread 2 (`ios-h264-enc`): encodes I420 frames into Annex-B H.264 via `openh264` with
//!   low-latency realtime settings (`skip_frames(false)`, `Complexity::Low`,
//!   `UsageType::CameraVideoRealTime`) and on-demand IDR injection for new/lagging viewers.

use bytes::Bytes;
use openh264::{
    OpenH264API,
    encoder::{BitRate, Complexity, Encoder as H264Encoder, EncoderConfig, FrameRate, FrameType, UsageType},
    formats::YUVBuffer,
};
use rusty_h265::Decoder as HevcDecoder;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{SyncSender, TrySendError, sync_channel},
};
use tokio::sync::mpsc as async_mpsc;

pub(super) const FALLBACK_AVC_CODEC: &str = "avc1.42c02a";

pub(super) struct EncodedFrame {
    pub data: Bytes,
    pub pts_us: u64,
    pub key: bool,
    pub width: u32,
    pub height: u32,
    pub codec: String,
}

struct HevcJob {
    data: Bytes,
    pts_us: u64,
    key: bool,
}

struct DecodedFrame {
    yuv: Vec<u8>,
    width: usize,
    height: usize,
    pts_us: u64,
    key: bool,
}

pub(super) struct Transcoder {
    in_tx: Option<SyncSender<HevcJob>>,
    force_key: Arc<AtomicBool>,
    dropped_delta: Arc<AtomicBool>,
}

impl Transcoder {
    pub(super) fn start(
        bit_rate: u32,
        max_fps: u32,
    ) -> (Self, async_mpsc::Receiver<EncodedFrame>) {
        let bit_rate = if bit_rate == 0 {
            8_000_000
        } else {
            bit_rate.clamp(1_000_000, 16_000_000)
        };
        let max_fps = if max_fps == 0 {
            60
        } else {
            max_fps.clamp(15, 60)
        };

        let (in_tx, in_rx) = sync_channel::<HevcJob>(4);
        let (mid_tx, mid_rx) = sync_channel::<DecodedFrame>(2);
        let (out_tx, out_rx) = async_mpsc::channel::<EncodedFrame>(8);

        let force_key = Arc::new(AtomicBool::new(true));
        let dropped_delta = Arc::new(AtomicBool::new(false));
        let dropped_dec = dropped_delta.clone();
        let force_key_enc = force_key.clone();

        let _ = std::thread::Builder::new()
            .name("ios-hevc-dec".into())
            .spawn(move || decode_loop(in_rx, mid_tx, dropped_dec));

        let _ = std::thread::Builder::new()
            .name("ios-h264-enc".into())
            .spawn(move || encode_loop(mid_rx, out_tx, force_key_enc, bit_rate, max_fps));

        (
            Self {
                in_tx: Some(in_tx),
                force_key,
                dropped_delta,
            },
            out_rx,
        )
    }

    /// Enqueue one HEVC Annex-B access unit without blocking the async RTP pump.
    ///
    /// Returns `true` if a delta frame had to be dropped due to backpressure, signaling the
    /// caller to request a fresh HEVC keyframe from the device.
    pub(super) fn push(&self, data: Bytes, pts_us: u64, key: bool) -> bool {
        let Some(tx) = &self.in_tx else {
            return false;
        };
        match tx.try_send(HevcJob { data, pts_us, key }) {
            Ok(()) => false,
            Err(TrySendError::Full(_)) => {
                if !key {
                    self.dropped_delta.store(true, Ordering::Release);
                    true
                } else {
                    // Keyframe arrived while decoder queue was saturated: note loss so decoder
                    // waits for next clean IDR rather than decoding broken references.
                    self.dropped_delta.store(true, Ordering::Release);
                    true
                }
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// Ask the H.264 encoder to emit an IDR (with SPS/PPS) on the very next encoded frame.
    pub(super) fn request_keyframe(&self) {
        self.force_key.store(true, Ordering::Release);
    }
}

impl Drop for Transcoder {
    fn drop(&mut self) {
        // Dropping the sender cleanly terminates decode_loop -> flushes -> terminates encode_loop.
        self.in_tx.take();
    }
}

fn decode_loop(
    in_rx: std::sync::mpsc::Receiver<HevcJob>,
    mid_tx: SyncSender<DecodedFrame>,
    dropped_delta: Arc<AtomicBool>,
) {
    let mut dec = HevcDecoder::new();
    let mut need_key = true;
    let mut last_pts = 0u64;

    let emit_ready = |dec: &mut HevcDecoder, fallback_pts: u64, hint_key: bool| -> bool {
        while let Ok(frame) = dec.next_frame() {
            let pts_us = frame
                .pts
                .and_then(|p| u64::try_from(p).ok())
                .unwrap_or(fallback_pts);
            let Some((width, height, yuv)) = frame_to_i420(&frame) else {
                continue;
            };
            let decoded = DecodedFrame {
                yuv,
                width,
                height,
                pts_us,
                key: hint_key,
            };
            if mid_tx.send(decoded).is_err() {
                return false;
            }
        }
        true
    };

    while let Ok(job) = in_rx.recv() {
        if dropped_delta.swap(false, Ordering::AcqRel) && !job.key {
            need_key = true;
        }
        if need_key {
            if !job.key {
                continue;
            }
            need_key = false;
        }
        last_pts = job.pts_us;
        if let Err(e) = dec.push_annexb(&job.data, Some(job.pts_us as i64)) {
            tracing::debug!("iOS HEVC decode error: {e:?}");
            if !job.key {
                need_key = true;
            }
            continue;
        }
        if !emit_ready(&mut dec, job.pts_us, job.key) {
            return;
        }
    }

    dec.flush();
    let _ = emit_ready(&mut dec, last_pts, false);
}

fn encode_loop(
    mid_rx: std::sync::mpsc::Receiver<DecodedFrame>,
    out_tx: async_mpsc::Sender<EncodedFrame>,
    force_key: Arc<AtomicBool>,
    bit_rate: u32,
    max_fps: u32,
) {
    let mut encoder: Option<(usize, usize, H264Encoder)> = None;
    let mut cur_codec = FALLBACK_AVC_CODEC.to_string();

    while let Ok(frame) = mid_rx.recv() {
        if frame.width < 2 || frame.height < 2 || frame.width % 2 != 0 || frame.height % 2 != 0 {
            continue;
        }
        let need_new = encoder
            .as_ref()
            .is_none_or(|(w, h, _)| *w != frame.width || *h != frame.height);
        if need_new {
            let cfg = EncoderConfig::new()
                .bitrate(BitRate::from_bps(bit_rate))
                .max_frame_rate(FrameRate::from_hz(max_fps as f32))
                .skip_frames(false)
                .complexity(Complexity::Low)
                .usage_type(UsageType::CameraVideoRealTime);
            match H264Encoder::with_api_config(OpenH264API::from_source(), cfg) {
                Ok(enc) => {
                    encoder = Some((frame.width, frame.height, enc));
                    force_key.store(true, Ordering::Release);
                }
                Err(e) => {
                    tracing::warn!("iOS OpenH264 encoder init failed: {e}");
                    return;
                }
            }
        }
        let (_, _, enc) = encoder.as_mut().unwrap();
        if force_key.swap(false, Ordering::AcqRel) || frame.key {
            enc.force_intra_frame();
        }
        let yuv = YUVBuffer::from_vec(frame.yuv, frame.width, frame.height);
        let bs = match enc.encode(&yuv) {
            Ok(bs) => bs,
            Err(e) => {
                tracing::debug!("iOS OpenH264 encode failed: {e}");
                continue;
            }
        };
        let ft = bs.frame_type();
        if matches!(ft, FrameType::Skip | FrameType::Invalid) {
            continue;
        }
        let bytes = bs.to_vec();
        if bytes.is_empty() {
            continue;
        }
        if let Some(sps_codec) = avc_codec_from_annexb(&bytes) {
            cur_codec = sps_codec;
        }
        let key = matches!(ft, FrameType::IDR | FrameType::I);
        let msg = EncodedFrame {
            data: Bytes::from(bytes),
            pts_us: frame.pts_us,
            key,
            width: frame.width as u32,
            height: frame.height as u32,
            codec: cur_codec.clone(),
        };
        if out_tx.blocking_send(msg).is_err() {
            return;
        }
    }
}

fn frame_to_i420(frame: &rusty_h265::Frame) -> Option<(usize, usize, Vec<u8>)> {
    let w = frame.width;
    let h = frame.height;
    let p = &frame.picture;
    if w < 2 || h < 2 {
        return None;
    }
    if p.chroma_format_idc == 1
        && p.bit_depth_luma == 8
        && p.bit_depth_chroma == 8
        && w % 2 == 0
        && h % 2 == 0
    {
        let expected = w * h * 3 / 2;
        let mut yuv = Vec::with_capacity(expected);
        frame.write_yuv(&mut yuv);
        if yuv.len() == expected {
            return Some((w, h, yuv));
        }
        return normalize_i420(
            &yuv,
            w,
            h,
            p.bit_depth_luma,
            p.bit_depth_chroma,
            p.chroma_format_idc,
        );
    }
    let mut raw = Vec::new();
    frame.write_yuv(&mut raw);
    normalize_i420(
        &raw,
        w,
        h,
        p.bit_depth_luma,
        p.bit_depth_chroma,
        p.chroma_format_idc,
    )
}

/// Convert `rusty_h265::Frame::write_yuv` output into even-dimension 8-bit planar I420.
fn normalize_i420(
    raw: &[u8],
    w: usize,
    h: usize,
    bit_depth_luma: u8,
    bit_depth_chroma: u8,
    chroma_format_idc: u8,
) -> Option<(usize, usize, Vec<u8>)> {
    let ew = w & !1;
    let eh = h & !1;
    if ew < 2 || eh < 2 {
        return None;
    }
    let wide = bit_depth_luma > 8 || bit_depth_chroma > 8;
    let bps = if wide { 2 } else { 1 };
    let y_samples = w * h;
    let y_bytes = y_samples * bps;
    if raw.len() < y_bytes {
        return None;
    }

    let shift_y = bit_depth_luma.saturating_sub(8);
    let shift_c = bit_depth_chroma.saturating_sub(8);

    let mut out = Vec::with_capacity(ew * eh * 3 / 2);
    // Y plane
    let y_src = &raw[..y_bytes];
    for row in 0..eh {
        let base = row * w * bps;
        if wide {
            for col in 0..ew {
                let off = base + col * 2;
                let v = u16::from_le_bytes([y_src[off], y_src[off + 1]]);
                out.push((v >> shift_y).min(255) as u8);
            }
        } else {
            out.extend_from_slice(&y_src[base..base + ew]);
        }
    }

    let cw_out = ew / 2;
    let ch_out = eh / 2;
    if chroma_format_idc == 0 {
        out.resize(ew * eh + cw_out * ch_out * 2, 128);
        return Some((ew, eh, out));
    }

    let (sw, sh) = match chroma_format_idc {
        1 => (2, 2),
        2 => (2, 1),
        3 => (1, 1),
        _ => return None,
    };
    let cw_in = w.div_ceil(sw);
    let ch_in = h.div_ceil(sh);
    let c_bytes = cw_in * ch_in * bps;
    if raw.len() < y_bytes + c_bytes * 2 {
        return None;
    }
    let u_src = &raw[y_bytes..y_bytes + c_bytes];
    let v_src = &raw[y_bytes + c_bytes..y_bytes + c_bytes * 2];

    for plane in [u_src, v_src] {
        for r in 0..ch_out {
            let src_r = if sh == 1 { r * 2 } else { r };
            let row_off = src_r * cw_in * bps;
            if wide {
                for c in 0..cw_out {
                    let src_c = if sw == 1 { c * 2 } else { c };
                    let off = row_off + src_c * 2;
                    let v = u16::from_le_bytes([plane[off], plane[off + 1]]);
                    out.push((v >> shift_c).min(255) as u8);
                }
            } else if sw == 2 {
                out.extend_from_slice(&plane[row_off..row_off + cw_out]);
            } else {
                for c in 0..cw_out {
                    out.push(plane[row_off + c * 2]);
                }
            }
        }
    }
    Some((ew, eh, out))
}

/// Extract WebCodecs `avc1.XXYYZZ` codec string from an Annex-B H.264 bitstream containing SPS.
pub(super) fn avc_codec_from_annexb(data: &[u8]) -> Option<String> {
    let mut i = 0;
    while i + 4 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            let start = if data[i + 2] == 1 {
                i + 3
            } else if i + 5 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                i + 4
            } else {
                i += 1;
                continue;
            };
            if start + 3 < data.len() && (data[start] & 0x1f) == 7 {
                return Some(format!(
                    "avc1.{:02x}{:02x}{:02x}",
                    data[start + 1],
                    data[start + 2],
                    data[start + 3]
                ));
            }
            i = start;
            continue;
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use openh264::{decoder::Decoder as H264Decoder, formats::YUVSource};

    // Synthetic 320x480 Annex-B HEVC IDR fixture shared with tools/test-ios.js.
    const HEVC_320X480_IDR_B64: &str = "AAAAAUABDAH//wFgAAADAJAAAAMAAAMAP5WYCQAAAAFCAQEBYAAAAwCQAAADAAADAD+gCggHhZZWaSTK5oCAAAADAIAAAA8EAAAAAUQBwXK0YkAAAAEoAa8IRBaIMYxSwPnul2oiH+BVSx4L+fyupNm2AURLQKhm2AVAgii34JMN9BAACKiHAAADAAVsAAADAACGgAAAAwADbgAAAwALSAACXg==";

    #[tokio::test]
    async fn transcodes_hevc_idr_to_valid_h264_annexb() {
        let hevc = base64::engine::general_purpose::STANDARD
            .decode(HEVC_320X480_IDR_B64)
            .unwrap();
        let (tx, mut rx) = Transcoder::start(4_000_000, 60);
        assert!(!tx.push(Bytes::from(hevc), 123_456, true));
        // Drop input handle to flush the single-frame DPB cleanly.
        drop(tx);

        let frame = rx.recv().await.expect("expected transcoded H.264 frame");
        assert_eq!((frame.width, frame.height), (320, 480));
        assert_eq!(frame.pts_us, 123_456);
        assert!(frame.key);
        assert!(frame.codec.starts_with("avc1."), "got codec {}", frame.codec);

        // Verify the emitted H.264 Annex-B frame decodes cleanly via OpenH264.
        let mut h264_dec = H264Decoder::new().unwrap();
        let decoded = h264_dec
            .decode(&frame.data)
            .unwrap()
            .expect("H.264 frame must decode");
        assert_eq!(decoded.dimensions(), (320, 480));
    }

    #[test]
    fn normalize_i420_handles_10bit_and_odd_dimensions() {
        // 5x3 10-bit 4:2:0 -> cropped to 4x2 8-bit I420
        let (w, h) = (5usize, 3usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2)); // 3x2
        let mut raw = Vec::new();
        for i in 0..(w * h) {
            let val: u16 = ((i as u16) * 40).min(1023);
            raw.extend_from_slice(&val.to_le_bytes());
        }
        for _ in 0..(cw * ch) {
            raw.extend_from_slice(&(512u16).to_le_bytes()); // U -> 128
        }
        for _ in 0..(cw * ch) {
            raw.extend_from_slice(&(768u16).to_le_bytes()); // V -> 192
        }
        let (ew, eh, out) = normalize_i420(&raw, w, h, 10, 10, 1).unwrap();
        assert_eq!((ew, eh), (4, 2));
        assert_eq!(out.len(), 4 * 2 * 3 / 2);
        // Row 0 of Y: samples 0, 40, 80, 120 >> 2 = 0, 10, 20, 30
        assert_eq!(&out[0..4], &[0, 10, 20, 30]);
        // Row 1 of Y (src row 1 starts at index 5): 200, 240, 280, 320 >> 2 = 50, 60, 70, 80
        assert_eq!(&out[4..8], &[50, 60, 70, 80]);
        assert_eq!(&out[8..10], &[128, 128]);
        assert_eq!(&out[10..12], &[192, 192]);
    }

    #[test]
    fn avc_codec_extracts_sps_profile_level() {
        let sample = [0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x2a, 0x00, 0x00, 0x01, 0x68];
        assert_eq!(avc_codec_from_annexb(&sample).as_deref(), Some("avc1.42c02a"));
    }
}

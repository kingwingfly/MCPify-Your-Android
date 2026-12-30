#[cfg(target_os = "macos")]
use std::ptr;
use std::sync::Once;

use anyhow::{Result, anyhow, bail};
use ffmpeg_next as ffmpeg;
use ffmpeg_next::ffi;
use ffmpeg_next::format::Pixel;
use ffmpeg_next::software::scaling::{Context as SwsContext, Flags as SwsFlags};
use rayon::prelude::*;
#[cfg(target_os = "macos")]
use tracing::warn;
use tracing::{debug, info};

pub const PMV1_MAGIC: &[u8; 4] = b"PMV1";
pub const PMV1_STREAM_HEADER_LEN: usize = 16;
pub const PMV1_PACKET_HEADER_LEN: usize = 20;
pub const PMV1_MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
pub const PMV1_MAX_DIMENSION: u32 = 8192;

pub const PMV1_CODEC_H264: u8 = 1;
pub const PMV1_CODEC_HEVC: u8 = 2;

pub const PMV1_FLAG_CONFIG: u32 = 0x01;
pub const PMV1_FLAG_KEYFRAME: u32 = 0x02;
pub const PMV1_FLAG_DIMENSION_CHANGE: u32 = 0x04;
pub const PMV1_FLAG_PAUSED_SENSITIVE: u32 = 0x08;

static FFMPEG_INIT: Once = Once::new();

pub fn ensure_ffmpeg_initialized() -> Result<()> {
    let mut init_err: Option<String> = None;
    FFMPEG_INIT.call_once(|| {
        if let Err(e) = ffmpeg::init() {
            init_err = Some(e.to_string());
        } else {
            unsafe {
                ffi::av_log_set_level(ffi::AV_LOG_ERROR);
            }
        }
    });
    if let Some(e) = init_err {
        bail!("failed to initialize FFmpeg: {e}");
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pmv1StreamHeader {
    pub codec_id: u8,
    #[allow(dead_code)]
    pub flags: u8,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pmv1PacketHeader {
    pub pts_us: u64,
    pub flags: u32,
    #[allow(dead_code)]
    pub width: u32,
    pub payload_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pmv1Event {
    Header(Pmv1StreamHeader),
    Packet {
        header: Pmv1PacketHeader,
        payload: Vec<u8>,
    },
}

pub fn parse_stream_header(raw: &[u8; PMV1_STREAM_HEADER_LEN]) -> Result<Pmv1StreamHeader> {
    if &raw[0..4] != PMV1_MAGIC {
        bail!("invalid PMV1 stream magic: {:?}", &raw[0..4]);
    }
    let codec_id = raw[4];
    if codec_id != PMV1_CODEC_H264 && codec_id != PMV1_CODEC_HEVC {
        bail!("unsupported PMV1 codec_id {codec_id}");
    }
    let flags = raw[5];
    let width = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let height = u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]);
    if width == 0 || height == 0 || width > PMV1_MAX_DIMENSION || height > PMV1_MAX_DIMENSION {
        bail!("invalid PMV1 stream dimensions {width}x{height}");
    }
    Ok(Pmv1StreamHeader {
        codec_id,
        flags,
        width,
        height,
    })
}

pub fn parse_packet_header(raw: &[u8; PMV1_PACKET_HEADER_LEN]) -> Result<Pmv1PacketHeader> {
    let pts_us = u64::from_be_bytes([
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]);
    let flags = u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let width = u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]);
    let payload_len = u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]) as usize;
    if payload_len > PMV1_MAX_PAYLOAD_BYTES {
        bail!(
            "PMV1 packet payload_len {payload_len} exceeds {} byte cap",
            PMV1_MAX_PAYLOAD_BYTES
        );
    }
    Ok(Pmv1PacketHeader {
        pts_us,
        flags,
        width,
        payload_len,
    })
}

pub fn parse_dimension_change_payload(payload: &[u8]) -> Result<(u32, u32)> {
    if payload.len() != 8 {
        bail!(
            "invalid PMV1 DIMENSION_CHANGE payload length {} (expected 8)",
            payload.len()
        );
    }
    let w = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let h = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    if w == 0 || h == 0 || w > PMV1_MAX_DIMENSION || h > PMV1_MAX_DIMENSION {
        bail!("invalid PMV1 DIMENSION_CHANGE dimensions {w}x{h}");
    }
    Ok((w, h))
}

/// Incremental chunk-safe parser for the `PMV1` binary video wire protocol.
#[derive(Default)]
pub struct Pmv1StreamReader {
    buf: Vec<u8>,
    header_parsed: bool,
    pending_packet: Option<Pmv1PacketHeader>,
}

impl Pmv1StreamReader {
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Pmv1Event>> {
        self.buf.extend_from_slice(chunk);
        let mut events = Vec::new();

        loop {
            if !self.header_parsed {
                if self.buf.len() < PMV1_STREAM_HEADER_LEN {
                    break;
                }
                let mut raw = [0u8; PMV1_STREAM_HEADER_LEN];
                raw.copy_from_slice(&self.buf[..PMV1_STREAM_HEADER_LEN]);
                self.buf.drain(..PMV1_STREAM_HEADER_LEN);
                let hdr = parse_stream_header(&raw)?;
                self.header_parsed = true;
                events.push(Pmv1Event::Header(hdr));
                continue;
            }

            if self.pending_packet.is_none() {
                if self.buf.len() < PMV1_PACKET_HEADER_LEN {
                    break;
                }
                let mut raw = [0u8; PMV1_PACKET_HEADER_LEN];
                raw.copy_from_slice(&self.buf[..PMV1_PACKET_HEADER_LEN]);
                self.buf.drain(..PMV1_PACKET_HEADER_LEN);
                let pkt_hdr = parse_packet_header(&raw)?;
                if pkt_hdr.payload_len == 0 {
                    events.push(Pmv1Event::Packet {
                        header: pkt_hdr,
                        payload: Vec::new(),
                    });
                    continue;
                }
                self.pending_packet = Some(pkt_hdr);
            }

            if let Some(pkt_hdr) = self.pending_packet {
                if self.buf.len() < pkt_hdr.payload_len {
                    break;
                }
                let payload: Vec<u8> = self.buf.drain(..pkt_hdr.payload_len).collect();
                self.pending_packet = None;
                events.push(Pmv1Event::Packet {
                    header: pkt_hdr,
                    payload,
                });
            }
        }

        Ok(events)
    }
}

/// Thread-safe wrapper for a retained immutable CoreVideo `CVPixelBuffer` delivered by VideoToolbox.
#[cfg(target_os = "macos")]
#[derive(Clone)]
pub struct SendablePixelBuffer(
    pub objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
);

// SAFETY: CoreVideo `CVPixelBuffer` CFRetain/CFRelease is atomic/thread-safe and decoded
// VideoToolbox frames are immutable IOSurface-backed read-only buffers handed off to Metal.
#[cfg(target_os = "macos")]
unsafe impl Send for SendablePixelBuffer {}
#[cfg(target_os = "macos")]
unsafe impl Sync for SendablePixelBuffer {}

pub enum DecodedFrame {
    #[cfg(target_os = "macos")]
    MetalSurface {
        buffer: SendablePixelBuffer,
        width: u32,
        height: u32,
    },
    Bgra {
        pixels: Vec<u8>,
        width: u32,
        height: u32,
    },
}

/// Converts an RGBA8 pixel buffer to BGRA8 in-place for `gpui::RenderImage`, using `rayon`
/// across pixel chunks for large images while avoiding thread-pool overhead on tiny icons.
pub fn rgba_to_bgra_in_place(pixels: &mut [u8]) {
    if pixels.len() >= 16 * 1024 {
        pixels.par_chunks_exact_mut(4).for_each(|px| {
            px.swap(0, 2);
        });
    } else {
        for px in pixels.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
    }
}

/// Computes the `ObjectFit::Contain` letterboxed rectangle `(x, y, w, h)` inside a viewport.
pub fn contain_rect(
    vp_x: f32,
    vp_y: f32,
    vp_w: f32,
    vp_h: f32,
    frame_w: u32,
    frame_h: u32,
) -> (f32, f32, f32, f32) {
    if vp_w <= 0.0 || vp_h <= 0.0 || frame_w == 0 || frame_h == 0 {
        return (vp_x, vp_y, 0.0, 0.0);
    }
    let fw = frame_w as f32;
    let fh = frame_h as f32;
    let scale = (vp_w / fw).min(vp_h / fh);
    let draw_w = fw * scale;
    let draw_h = fh * scale;
    let draw_x = vp_x + (vp_w - draw_w) * 0.5;
    let draw_y = vp_y + (vp_h - draw_h) * 0.5;
    (draw_x, draw_y, draw_w, draw_h)
}

/// Maps a window point `(px, py)` inside a viewport to Android VirtualDisplay pixel coordinates.
/// When `clamp == false`, returns `None` outside the letterboxed frame area.
/// When `clamp == true` (used for ongoing drag moves), clamps to `[0..vd_w, 0..vd_h]`.
#[allow(clippy::too_many_arguments)]
pub fn map_window_point_to_vd(
    px: f32,
    py: f32,
    vp_x: f32,
    vp_y: f32,
    vp_w: f32,
    vp_h: f32,
    vd_w: u32,
    vd_h: u32,
    clamp: bool,
) -> Option<(f32, f32)> {
    let (dx, dy, dw, dh) = contain_rect(vp_x, vp_y, vp_w, vp_h, vd_w, vd_h);
    if dw <= 0.0 || dh <= 0.0 {
        return None;
    }
    let norm_x = (px - dx) / dw;
    let norm_y = (py - dy) / dh;
    if !clamp && !(0.0..=1.0).contains(&norm_x) || !clamp && !(0.0..=1.0).contains(&norm_y) {
        return None;
    }
    let nx = norm_x.clamp(0.0, 1.0);
    let ny = norm_y.clamp(0.0, 1.0);
    let max_x = (vd_w.saturating_sub(1)) as f32;
    let max_y = (vd_h.saturating_sub(1)) as f32;
    Some((
        (nx * vd_w as f32).clamp(0.0, max_x),
        (ny * vd_h as f32).clamp(0.0, max_y),
    ))
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn select_videotoolbox_format(
    _ctx: *mut ffi::AVCodecContext,
    pix_fmts: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    if pix_fmts.is_null() {
        return ffi::AVPixelFormat::AV_PIX_FMT_NONE;
    }
    let mut cur = pix_fmts;
    let mut fallback = ffi::AVPixelFormat::AV_PIX_FMT_NONE;
    unsafe {
        while *cur != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *cur == ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX {
                return ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX;
            }
            if fallback == ffi::AVPixelFormat::AV_PIX_FMT_NONE {
                fallback = *cur;
            }
            cur = cur.add(1);
        }
    }
    fallback
}

/// Hardware-accelerated (VideoToolbox on macOS) + cross-platform software FFmpeg H.264/HEVC decoder.
pub struct VideoDecoder {
    codec_id: u8,
    decoder: ffmpeg::codec::decoder::Video,
    sws: Option<SwsContext>,
    sws_key: Option<(Pixel, u32, u32)>,
    hw_active: bool,
    cached_config: Option<Vec<u8>>,
}

impl VideoDecoder {
    pub fn new(codec_id: u8) -> Result<Self> {
        ensure_ffmpeg_initialized()?;
        let ff_id = match codec_id {
            PMV1_CODEC_H264 => ffmpeg::codec::Id::H264,
            PMV1_CODEC_HEVC => ffmpeg::codec::Id::HEVC,
            other => bail!("unsupported PMV1 codec_id {other}"),
        };
        let codec = ffmpeg::decoder::find(ff_id)
            .ok_or_else(|| anyhow!("FFmpeg decoder not found for codec {ff_id:?}"))?;

        let mut ctx = ffmpeg::codec::Context::new_with_codec(codec);
        #[allow(unused_mut)]
        let mut hw_active = false;

        unsafe {
            let raw = ctx.as_mut_ptr();
            (*raw).flags |= ffi::AV_CODEC_FLAG_LOW_DELAY as libc::c_int;
            (*raw).flags2 |= ffi::AV_CODEC_FLAG2_FAST as libc::c_int;

            #[cfg(target_os = "macos")]
            {
                let mut hw_dev: *mut ffi::AVBufferRef = ptr::null_mut();
                let rc = ffi::av_hwdevice_ctx_create(
                    &mut hw_dev,
                    ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
                    ptr::null(),
                    ptr::null_mut(),
                    0,
                );
                if rc == 0 && !hw_dev.is_null() {
                    (*raw).hw_device_ctx = ffi::av_buffer_ref(hw_dev);
                    ffi::av_buffer_unref(&mut hw_dev);
                    (*raw).get_format = Some(select_videotoolbox_format);
                    hw_active = true;
                } else {
                    warn!(
                        rc,
                        "VideoToolbox hwdevice unavailable; falling back to software FFmpeg decode"
                    );
                }
            }
        }

        let decoder = ctx
            .decoder()
            .open_as(codec)
            .map_err(|e| anyhow!("failed to open FFmpeg decoder {ff_id:?}: {e}"))?
            .video()
            .map_err(|e| anyhow!("opened FFmpeg codec is not video: {e}"))?;

        info!(codec_id, hw_active, "initialized FFmpeg video decoder");
        Ok(Self {
            codec_id,
            decoder,
            sws: None,
            sws_key: None,
            hw_active,
            cached_config: None,
        })
    }

    /// Rebuilds the decoder & scaler cleanly on `PMV1_FLAG_DIMENSION_CHANGE`.
    pub fn reset_for_dimension_change(&mut self) -> Result<()> {
        let fresh = Self::new(self.codec_id)?;
        *self = fresh;
        Ok(())
    }

    /// Feeds one `PMV1` Annex-B packet into FFmpeg and returns zero or more decoded frames.
    pub fn decode_packet(
        &mut self,
        pts_us: u64,
        flags: u32,
        payload: &[u8],
    ) -> Result<Vec<DecodedFrame>> {
        if payload.is_empty() {
            return Ok(Vec::new());
        }
        if flags & PMV1_FLAG_CONFIG != 0 {
            self.cached_config = Some(payload.to_vec());
        }

        // If this is a keyframe and the stream didn't inline SPS/PPS (or we recreated the decoder),
        // pass cached config cleanly first when the payload doesn't already start with it.
        let packet_bytes: std::borrow::Cow<'_, [u8]> = if flags & PMV1_FLAG_KEYFRAME != 0 {
            if let Some(ref cfg) = self.cached_config {
                if !payload.starts_with(cfg) {
                    let mut combined = Vec::with_capacity(cfg.len() + payload.len());
                    combined.extend_from_slice(cfg);
                    combined.extend_from_slice(payload);
                    std::borrow::Cow::Owned(combined)
                } else {
                    std::borrow::Cow::Borrowed(payload)
                }
            } else {
                std::borrow::Cow::Borrowed(payload)
            }
        } else {
            std::borrow::Cow::Borrowed(payload)
        };

        let mut pkt = ffmpeg::Packet::copy(&packet_bytes);
        pkt.set_pts(Some(pts_us as i64));
        pkt.set_dts(Some(pts_us as i64));

        if let Err(e) = self.decoder.send_packet(&pkt) {
            debug!(error = %e, flags, len = payload.len(), "avcodec_send_packet returned non-fatal error");
            return Ok(Vec::new());
        }

        let mut out = Vec::new();
        let mut frame = ffmpeg::frame::Video::empty();
        while self.decoder.receive_frame(&mut frame).is_ok() {
            if let Some(decoded) = self.convert_frame(&frame)? {
                out.push(decoded);
            }
        }
        Ok(out)
    }

    fn convert_frame(&mut self, frame: &ffmpeg::frame::Video) -> Result<Option<DecodedFrame>> {
        let w = frame.width();
        let h = frame.height();
        if w == 0 || h == 0 {
            return Ok(None);
        }

        let raw_fmt = unsafe { (*frame.as_ptr()).format };

        #[cfg(target_os = "macos")]
        if self.hw_active && raw_fmt == ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX as libc::c_int {
            use objc2_core_foundation::CFRetained;
            use objc2_core_video::{
                CVPixelBuffer, CVPixelBufferGetPixelFormatType,
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            };
            use std::ptr::NonNull;

            let raw_cv = unsafe { (*frame.as_ptr()).data[3] as *mut CVPixelBuffer };
            if let Some(nn) = NonNull::new(raw_cv) {
                let cv_ref: &CVPixelBuffer = unsafe { nn.as_ref() };
                let pix_type = CVPixelBufferGetPixelFormatType(cv_ref);
                if pix_type == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange {
                    let retained = unsafe { CFRetained::retain(nn) };
                    return Ok(Some(DecodedFrame::MetalSurface {
                        buffer: SendablePixelBuffer(retained),
                        width: w,
                        height: h,
                    }));
                }
            }

            // Hardware pixel format isn't `420f` (e.g. limited-range `420v` or 10-bit `p010`);
            // transfer to CPU frame and convert cleanly to BGRA.
            let mut sw_frame = ffmpeg::frame::Video::empty();
            let rc =
                unsafe { ffi::av_hwframe_transfer_data(sw_frame.as_mut_ptr(), frame.as_ptr(), 0) };
            if rc < 0 {
                bail!("av_hwframe_transfer_data failed: {rc}");
            }
            return self.scale_to_bgra(&sw_frame).map(Some);
        }

        let _ = (raw_fmt, self.hw_active);
        self.scale_to_bgra(frame).map(Some)
    }

    fn scale_to_bgra(&mut self, src: &ffmpeg::frame::Video) -> Result<DecodedFrame> {
        let w = src.width();
        let h = src.height();
        let fmt = src.format();
        if w == 0 || h == 0 {
            bail!("cannot scale empty video frame");
        }

        let key = (fmt, w, h);
        if self.sws_key != Some(key) || self.sws.is_none() {
            let ctx =
                SwsContext::get(fmt, w, h, Pixel::BGRA, w, h, SwsFlags::BILINEAR).map_err(|e| {
                    anyhow!("failed to create SwsContext ({fmt:?} {w}x{h} -> BGRA): {e}")
                })?;
            self.sws = Some(ctx);
            self.sws_key = Some(key);
        }

        let mut bgra = ffmpeg::frame::Video::new(Pixel::BGRA, w, h);
        self.sws
            .as_mut()
            .unwrap()
            .run(src, &mut bgra)
            .map_err(|e| anyhow!("sws_scale failed: {e}"))?;

        let row_bytes = (w as usize) * 4;
        let stride = bgra.stride(0);
        let plane = bgra.data(0);
        let h_usize = h as usize;
        let mut pixels = vec![0u8; row_bytes * h_usize];
        pixels
            .par_chunks_exact_mut(row_bytes)
            .enumerate()
            .for_each(|(y, dst_row)| {
                let start = y * stride;
                let end = start + row_bytes;
                if end <= plane.len() {
                    dst_row.copy_from_slice(&plane[start..end]);
                }
            });
        Ok(DecodedFrame::Bgra {
            pixels,
            width: w,
            height: h,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_stream_header(codec: u8, flags: u8, w: u32, h: u32) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(PMV1_MAGIC);
        out[4] = codec;
        out[5] = flags;
        out[8..12].copy_from_slice(&w.to_be_bytes());
        out[12..16].copy_from_slice(&h.to_be_bytes());
        out
    }

    fn encode_packet(pts_us: u64, flags: u32, width: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(20 + payload.len());
        out.extend_from_slice(&pts_us.to_be_bytes());
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn pmv1_incremental_reader_parses_split_chunks_and_enforces_caps() {
        let mut wire = Vec::new();
        wire.extend_from_slice(&encode_stream_header(PMV1_CODEC_H264, 0x01, 1080, 2340));
        wire.extend_from_slice(&encode_packet(
            1000,
            PMV1_FLAG_CONFIG,
            1080,
            &[0, 0, 0, 1, 0x67],
        ));
        wire.extend_from_slice(&encode_packet(2000, PMV1_FLAG_PAUSED_SENSITIVE, 1080, &[]));
        let mut dim_payload = Vec::new();
        dim_payload.extend_from_slice(&720u32.to_be_bytes());
        dim_payload.extend_from_slice(&1560u32.to_be_bytes());
        wire.extend_from_slice(&encode_packet(
            3000,
            PMV1_FLAG_DIMENSION_CHANGE,
            720,
            &dim_payload,
        ));

        // Feed 3 bytes at a time to stress chunk boundaries
        let mut reader = Pmv1StreamReader::default();
        let mut events = Vec::new();
        for chunk in wire.chunks(3) {
            events.extend(reader.push(chunk).unwrap());
        }
        assert_eq!(events.len(), 4);
        assert_eq!(
            events[0],
            Pmv1Event::Header(Pmv1StreamHeader {
                codec_id: PMV1_CODEC_H264,
                flags: 0x01,
                width: 1080,
                height: 2340,
            })
        );
        match &events[1] {
            Pmv1Event::Packet { header, payload } => {
                assert_eq!(header.pts_us, 1000);
                assert_eq!(header.flags, PMV1_FLAG_CONFIG);
                assert_eq!(payload, &[0, 0, 0, 1, 0x67]);
            }
            _ => panic!("expected packet 1"),
        }
        match &events[2] {
            Pmv1Event::Packet { header, payload } => {
                assert_eq!(header.flags, PMV1_FLAG_PAUSED_SENSITIVE);
                assert!(payload.is_empty());
            }
            _ => panic!("expected packet 2"),
        }
        match &events[3] {
            Pmv1Event::Packet { header, payload } => {
                assert_eq!(header.flags, PMV1_FLAG_DIMENSION_CHANGE);
                assert_eq!(
                    parse_dimension_change_payload(payload).unwrap(),
                    (720, 1560)
                );
            }
            _ => panic!("expected packet 3"),
        }

        // Reject oversized payload > 4 MiB
        let mut bad_pkt = [0u8; 20];
        bad_pkt[16..20].copy_from_slice(&((PMV1_MAX_PAYLOAD_BYTES as u32) + 1).to_be_bytes());
        assert!(parse_packet_header(&bad_pkt).is_err());

        // Reject invalid magic
        let bad_hdr = [0u8; 16];
        assert!(parse_stream_header(&bad_hdr).is_err());
    }

    #[test]
    fn coordinate_mapping_preserves_aspect_ratio_and_letterbox_margins() {
        // Wide viewport (800x600) containing portrait phone (1080x2160 = 1:2)
        // Drawn rect should be centered 300x600 at x=250..550, y=0..600
        let (dx, dy, dw, dh) = contain_rect(0.0, 0.0, 800.0, 600.0, 1080, 2160);
        assert!((dx - 250.0).abs() < 0.01);
        assert!((dy - 0.0).abs() < 0.01);
        assert!((dw - 300.0).abs() < 0.01);
        assert!((dh - 600.0).abs() < 0.01);

        // Click in left pillarbox returns None when clamp=false, clamped to x=0 when clamp=true
        assert_eq!(
            map_window_point_to_vd(100.0, 300.0, 0.0, 0.0, 800.0, 600.0, 1080, 2160, false),
            None
        );
        let (cx, cy) =
            map_window_point_to_vd(100.0, 300.0, 0.0, 0.0, 800.0, 600.0, 1080, 2160, true).unwrap();
        assert!((cx - 0.0).abs() < 0.01);
        assert!((cy - 1080.0).abs() < 1.0);

        // Center click maps exactly to center of phone display (540, 1080)
        let (mx, my) =
            map_window_point_to_vd(400.0, 300.0, 0.0, 0.0, 800.0, 600.0, 1080, 2160, false)
                .unwrap();
        assert!((mx - 540.0).abs() < 0.5);
        assert!((my - 1080.0).abs() < 0.5);
    }

    #[test]
    fn header_and_editor_align_below_toolbar_with_vertical_letterboxing() {
        // 992 × 1748, displayed at half size in a 496 × 960 viewport.
        // The first 48 px belong to the toolbar and the next 43 px to the top margin.
        let map = |x, y| map_window_point_to_vd(x, y, 12., 48., 496., 960., 992, 1748, false);
        assert_eq!(map(88., 90.), None);
        assert_eq!(map(88., 125.), Some((152., 68.)));
        assert_eq!(map(88., 170.), Some((152., 158.)));
        assert_eq!(map(308., 528.), Some((592., 874.)));
        assert_eq!(map(260., 908.), Some((496., 1634.)));
        assert_eq!(map(260., 966.), None);
    }

    #[test]
    fn parallel_rgba_to_bgra_swizzle_swaps_red_and_blue_channels() {
        let mut small = vec![10, 20, 30, 255, 1, 2, 3, 128];
        rgba_to_bgra_in_place(&mut small);
        assert_eq!(small, vec![30, 20, 10, 255, 3, 2, 1, 128]);

        // Exercise rayon parallel path (>= 16 KiB)
        let mut large = vec![0u8; 32 * 1024];
        for px in large.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        }
        rgba_to_bgra_in_place(&mut large);
        assert!(
            large
                .as_chunks::<4>()
                .0
                .iter()
                .all(|&px| px == [0xCC, 0xBB, 0xAA, 0xDD])
        );
    }
}

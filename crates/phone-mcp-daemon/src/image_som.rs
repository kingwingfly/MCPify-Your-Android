use std::io::Cursor;

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use fast_image_resize::{PixelType, Resizer, images::Image as FirImage};
use image::{
    DynamicImage, ImageFormat, Rgba, RgbaImage, codecs::jpeg::JpegEncoder,
};
use noto_sans_mono_bitmap::{FontWeight, RasterHeight, get_raster};

use phone_mcp_core::types::UiElement;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputImageFormat {
    Jpeg,
    Png,
}

impl OutputImageFormat {
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProcessedScreenshot {
    pub orig_w: u32,
    pub orig_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub scale: f32,
    pub mime_type: &'static str,
    pub encoded_bytes: usize,
    pub base64_data: String,
    pub som_count: usize,
}

const SOM_PALETTE: [[u8; 3]; 6] = [
    [230, 57, 70],   // vivid red
    [29, 132, 181],  // strong blue
    [42, 157, 143],  // teal green
    [233, 138, 21],  // amber orange
    [131, 56, 236],  // purple
    [214, 40, 114],  // magenta
];

pub fn process_screenshot(
    png_bytes: &[u8],
    max_long_edge: u32,
    format: OutputImageFormat,
    jpeg_quality: u8,
    som_elements: Option<&[UiElement]>,
) -> Result<ProcessedScreenshot> {
    let decoded = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)
        .or_else(|_| image::load_from_memory(png_bytes))
        .context("decode screencap image")?;
    let rgba = decoded.to_rgba8();
    let (orig_w, orig_h) = rgba.dimensions();
    if orig_w == 0 || orig_h == 0 {
        return Err(anyhow!("empty screenshot dimensions"));
    }

    let max_edge = max_long_edge.clamp(256, 1600);
    let long_edge = orig_w.max(orig_h);
    let (mut canvas, out_w, out_h, scale) = if long_edge > max_edge {
        let scale = max_edge as f32 / long_edge as f32;
        let out_w = ((orig_w as f32 * scale).round() as u32).max(1);
        let out_h = ((orig_h as f32 * scale).round() as u32).max(1);

        let src = FirImage::from_vec_u8(orig_w, orig_h, rgba.into_raw(), PixelType::U8x4)
            .map_err(|e| anyhow!("fast_image_resize src init failed: {e}"))?;
        let mut dst = FirImage::new(out_w, out_h, PixelType::U8x4);
        let mut resizer = Resizer::new();
        resizer
            .resize(&src, &mut dst, None)
            .map_err(|e| anyhow!("fast_image_resize resize failed: {e}"))?;
        let resized = RgbaImage::from_raw(out_w, out_h, dst.into_vec())
            .ok_or_else(|| anyhow!("RgbaImage::from_raw failed"))?;
        (resized, out_w, out_h, scale)
    } else {
        (rgba, orig_w, orig_h, 1.0f32)
    };

    let mut som_count = 0usize;
    if let Some(elems) = som_elements {
        som_count = draw_som_overlay(&mut canvas, elems, scale);
    }

    let mut encoded = Vec::with_capacity(64 * 1024);
    match format {
        OutputImageFormat::Jpeg => {
            let rgb = DynamicImage::ImageRgba8(canvas).to_rgb8();
            let q = jpeg_quality.clamp(30, 95);
            let mut enc = JpegEncoder::new_with_quality(&mut encoded, q);
            enc.encode_image(&rgb).context("encode jpeg")?;
        }
        OutputImageFormat::Png => {
            let mut cur = Cursor::new(&mut encoded);
            DynamicImage::ImageRgba8(canvas)
                .write_to(&mut cur, ImageFormat::Png)
                .context("encode png")?;
        }
    }

    let encoded_bytes = encoded.len();
    let base64_data = base64::engine::general_purpose::STANDARD.encode(&encoded);

    Ok(ProcessedScreenshot {
        orig_w,
        orig_h,
        out_w,
        out_h,
        scale,
        mime_type: format.mime_type(),
        encoded_bytes,
        base64_data,
        som_count,
    })
}

/// Fast NEON downscale by `max_width` (clamped `160..=720`) + JPEG encode (`30..=85`)
/// for live VirtualDisplay preview streams (`GET /internal/vd/.../frame` & `ui_rpc` `get_vd_frame`).
pub fn encode_preview_jpeg(
    png_bytes: &[u8],
    max_width: u32,
    jpeg_quality: u8,
) -> Result<(Vec<u8>, u32, u32)> {
    let decoded = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)
        .or_else(|_| image::load_from_memory(png_bytes))
        .context("decode preview png")?;
    let rgba = decoded.to_rgba8();
    let (orig_w, orig_h) = rgba.dimensions();
    if orig_w == 0 || orig_h == 0 {
        return Err(anyhow!("empty preview image dimensions"));
    }

    let target_max_w = max_width.clamp(160, 720);
    let (canvas, out_w, out_h) = if orig_w > target_max_w {
        let scale = target_max_w as f32 / orig_w as f32;
        let out_w = target_max_w;
        let out_h = ((orig_h as f32 * scale).round() as u32).max(1);

        let src = FirImage::from_vec_u8(orig_w, orig_h, rgba.into_raw(), PixelType::U8x4)
            .map_err(|e| anyhow!("fast_image_resize src init failed: {e}"))?;
        let mut dst = FirImage::new(out_w, out_h, PixelType::U8x4);
        let mut resizer = Resizer::new();
        resizer
            .resize(&src, &mut dst, None)
            .map_err(|e| anyhow!("fast_image_resize resize failed: {e}"))?;
        let resized = RgbaImage::from_raw(out_w, out_h, dst.into_vec())
            .ok_or_else(|| anyhow!("RgbaImage::from_raw failed"))?;
        (resized, out_w, out_h)
    } else {
        (rgba, orig_w, orig_h)
    };

    let rgb = DynamicImage::ImageRgba8(canvas).to_rgb8();
    let q = jpeg_quality.clamp(30, 85);
    let mut encoded = Vec::with_capacity(24 * 1024);
    let mut enc = JpegEncoder::new_with_quality(&mut encoded, q);
    enc.encode_image(&rgb).context("encode preview jpeg")?;
    Ok((encoded, out_w, out_h))
}

fn draw_som_overlay(img: &mut RgbaImage, elems: &[UiElement], scale: f32) -> usize {
    let (w, h) = img.dimensions();
    let mut drawn = 0usize;

    for el in elems {
        let x1 = ((el.bounds[0] as f32 * scale).round() as i32).clamp(0, w as i32 - 1);
        let y1 = ((el.bounds[1] as f32 * scale).round() as i32).clamp(0, h as i32 - 1);
        let x2 = ((el.bounds[2] as f32 * scale).round() as i32).clamp(0, w as i32 - 1);
        let y2 = ((el.bounds[3] as f32 * scale).round() as i32).clamp(0, h as i32 - 1);
        if x2 - x1 < 4 || y2 - y1 < 4 {
            continue;
        }

        let rgb = SOM_PALETTE[(el.eid as usize) % SOM_PALETTE.len()];
        let color = Rgba([rgb[0], rgb[1], rgb[2], 255]);
        draw_rect_outline(img, x1, y1, x2, y2, 2, color);

        let label = el.eid.to_string();
        draw_badge(img, x1, y1, &label, color);
        drawn += 1;
    }
    drawn
}

fn draw_rect_outline(img: &mut RgbaImage, x1: i32, y1: i32, x2: i32, y2: i32, thickness: i32, color: Rgba<u8>) {
    let (w, h) = img.dimensions();
    let wi = w as i32;
    let hi = h as i32;
    for t in 0..thickness {
        let top = (y1 + t).clamp(0, hi - 1);
        let bot = (y2 - t).clamp(0, hi - 1);
        let left = (x1 + t).clamp(0, wi - 1);
        let right = (x2 - t).clamp(0, wi - 1);
        for x in left..=right {
            img.put_pixel(x as u32, top as u32, color);
            img.put_pixel(x as u32, bot as u32, color);
        }
        for y in top..=bot {
            img.put_pixel(left as u32, y as u32, color);
            img.put_pixel(right as u32, y as u32, color);
        }
    }
}

fn draw_badge(img: &mut RgbaImage, anchor_x: i32, anchor_y: i32, text: &str, bg: Rgba<u8>) {
    let (w, h) = img.dimensions();
    let pad_x = 3i32;
    let pad_y = 2i32;
    let mut glyphs = Vec::with_capacity(text.len());
    let mut text_w = 0i32;
    let mut text_h = 0i32;

    for ch in text.chars() {
        if let Some(r) = get_raster(ch, FontWeight::Regular, RasterHeight::Size16) {
            text_w += r.width() as i32;
            text_h = text_h.max(r.height() as i32);
            glyphs.push(r);
        }
    }
    if glyphs.is_empty() {
        return;
    }

    let badge_w = text_w + pad_x * 2;
    let badge_h = text_h + pad_y * 2;
    let bx = anchor_x.clamp(0, (w as i32 - badge_w).max(0));
    let by = anchor_y.clamp(0, (h as i32 - badge_h).max(0));

    // Solid colored pill background with 1px dark border
    for y in by..(by + badge_h).min(h as i32) {
        for x in bx..(bx + badge_w).min(w as i32) {
            let is_border = x == bx || y == by || x == bx + badge_w - 1 || y == by + badge_h - 1;
            let px = if is_border {
                Rgba([16, 16, 16, 255])
            } else {
                bg
            };
            img.put_pixel(x as u32, y as u32, px);
        }
    }

    // Alpha-blend white anti-aliased glyphs on top of pill background
    let mut cursor_x = bx + pad_x;
    let cursor_y = by + pad_y;
    for glyph in glyphs {
        for (gy, row) in glyph.rows().enumerate() {
            for (gx, &alpha) in row.iter().enumerate() {
                if alpha == 0 {
                    continue;
                }
                let px = cursor_x + gx as i32;
                let py = cursor_y + gy as i32;
                if px >= 0 && py >= 0 && (px as u32) < w && (py as u32) < h {
                    let dst = img.get_pixel(px as u32, py as u32).0;
                    let a = alpha as u16;
                    let inv = 255 - a;
                    let blended = Rgba([
                        ((255 * a + dst[0] as u16 * inv) / 255) as u8,
                        ((255 * a + dst[1] as u16 * inv) / 255) as u8,
                        ((255 * a + dst[2] as u16 * inv) / 255) as u8,
                        255,
                    ]);
                    img.put_pixel(px as u32, py as u32, blended);
                }
            }
        }
        cursor_x += glyph.width() as i32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resizes_and_renders_som_badges_to_jpeg() {
        let mut src = RgbaImage::new(1080, 2340);
        for p in src.pixels_mut() {
            *p = Rgba([240, 240, 245, 255]);
        }
        let mut png_buf = Vec::new();
        DynamicImage::ImageRgba8(src)
            .write_to(&mut Cursor::new(&mut png_buf), ImageFormat::Png)
            .unwrap();

        let elems = vec![UiElement {
            eid: 12,
            class_short: "TextView".into(),
            text: Some("OK".into()),
            desc: None,
            res_id: None,
            bounds: [100, 200, 400, 320],
            center: [250, 260],
            clickable: true,
            scrollable: false,
            editable: false,
            checked: None,
            enabled: true,
        }];

        let res = process_screenshot(&png_buf, 1024, OutputImageFormat::Jpeg, 78, Some(&elems)).unwrap();
        assert_eq!(res.orig_w, 1080);
        assert_eq!(res.orig_h, 2340);
        assert_eq!(res.out_h, 1024);
        assert!(res.out_w > 400 && res.out_w < 500);
        assert_eq!(res.som_count, 1);
        assert_eq!(res.mime_type, "image/jpeg");
        assert!(!res.base64_data.is_empty());
    }
}

//! Apple Music-style lyric card artwork, rendered in-process by `!lyrics`.
//!
//! Live sync posts a native Discord Components V2 container: the lyric lines,
//! progress and stop button are native components that Discord edits in place
//! (no attachment swap, no loading flicker, and always current after a channel
//! remount). The container is topped by a static 1600x900 header banner
//! rendered here from the album art — blurred/darkened art backdrop, rounded
//! album-art thumbnail, title and artist — plus an accent colour sampled from
//! the art. The banner and accent never change during a song, so the message's
//! per-line edits only touch text components.
//!
//! Rendering is pure Rust (`image` + `ab_glyph`) with Inter TTF subsets
//! bundled under `assets/fonts/`, so the runtime container needs no fonts.

use std::sync::OnceLock;

use ab_glyph::{Font, FontArc, GlyphId, PxScale, ScaleFont, point};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, Rgba, RgbaImage};

use crate::commands::controls::PANEL_COLOR;

/// Banner dimensions (16:9, matching the Apple Music-style card).
const WIDTH: u32 = 1600;
const HEIGHT: u32 = 900;
/// JPEG quality for the banner attachment.
const JPEG_QUALITY: u8 = 82;
/// Widest the header title/artist may be before they are shrunk.
const HEADER_TEXT_X: f32 = 200.0;
const HEADER_TEXT_WIDTH: f32 = 1320.0;

const WHITE: Rgba<u8> = Rgba([255, 255, 255, 255]);
const DIM: Rgba<u8> = Rgba([0xb2, 0xb9, 0xc4, 255]);

fn rgb(r: u8, g: u8, b: u8) -> Rgba<u8> {
    Rgba([r, g, b, 255])
}

fn u8c(v: f32) -> u8 {
    v.clamp(0.0, 255.0) as u8
}

fn hash2(x: u32, y: u32) -> u32 {
    let mut h = x.wrapping_mul(2654435761) ^ y.wrapping_mul(374761393);
    h ^= h >> 13;
    h = h.wrapping_mul(0x85ebca6b);
    h ^= h >> 15;
    h.wrapping_mul(0xc2b2ae35)
}

// ---------- pixel helpers ----------

fn blend_pixel(img: &mut RgbaImage, x: i64, y: i64, color: Rgba<u8>, cov: f32) {
    if cov <= 0.0 || x < 0 || y < 0 || x >= img.width() as i64 || y >= img.height() as i64 {
        return;
    }
    let a = cov.clamp(0.0, 1.0);
    let p = img.get_pixel(x as u32, y as u32);
    img.put_pixel(
        x as u32,
        y as u32,
        Rgba([
            u8c(color[0] as f32 * a + p[0] as f32 * (1.0 - a)),
            u8c(color[1] as f32 * a + p[1] as f32 * (1.0 - a)),
            u8c(color[2] as f32 * a + p[2] as f32 * (1.0 - a)),
            255,
        ]),
    );
}

fn darken(img: &mut RgbaImage, factor: f32) {
    for p in img.pixels_mut() {
        p[0] = u8c(p[0] as f32 * factor);
        p[1] = u8c(p[1] as f32 * factor);
        p[2] = u8c(p[2] as f32 * factor);
    }
}

fn vignette(img: &mut RgbaImage, strength: f32) {
    let w = img.width() as f32;
    let h = img.height() as f32;
    let cx = w / 2.0;
    let cy = h / 2.0;
    let maxd = (cx * cx + cy * cy).sqrt();
    for (x, y, p) in img.enumerate_pixels_mut() {
        let dx = x as f32 - cx;
        let dy = y as f32 - cy;
        let d = (dx * dx + dy * dy).sqrt() / maxd;
        let f = 1.0 - strength * d * d * d;
        p[0] = u8c(p[0] as f32 * f);
        p[1] = u8c(p[1] as f32 * f);
        p[2] = u8c(p[2] as f32 * f);
    }
}

fn scrim(img: &mut RgbaImage, top_a: f32, bot_a: f32, tint: Rgba<u8>) {
    let h = img.height();
    for y in 0..h {
        let t = y as f32 / (h - 1).max(1) as f32;
        let a = top_a + (bot_a - top_a) * t * t;
        for x in 0..img.width() {
            let p = img.get_pixel(x, y);
            img.put_pixel(
                x,
                y,
                Rgba([
                    u8c(p[0] as f32 * (1.0 - a) + tint[0] as f32 * a),
                    u8c(p[1] as f32 * (1.0 - a) + tint[1] as f32 * a),
                    u8c(p[2] as f32 * (1.0 - a) + tint[2] as f32 * a),
                    255,
                ]),
            );
        }
    }
}

/// Fine monochrome grain: hides banding in the smooth blurred backdrop and
/// adds the subtle texture of the Apple Music lyric screen.
fn grain(img: &mut RgbaImage, amt: f32) {
    for (x, y, p) in img.enumerate_pixels_mut() {
        let n = (hash2(x, y) & 0xff) as f32 / 255.0 * amt - amt * 0.5;
        p[0] = u8c(p[0] as f32 + n);
        p[1] = u8c(p[1] as f32 + n);
        p[2] = u8c(p[2] as f32 + n);
        p[3] = 255;
    }
}

// ---------- rounded shapes ----------

/// Signed-distance coverage of a rounded rectangle at pixel centre `(px, py)`.
fn rr_cov(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
    let hw = (x1 - x0) * 0.5;
    let hh = (y1 - y0) * 0.5;
    let cx = x0 + hw;
    let cy = y0 + hh;
    let rx = (hw - r).max(0.0);
    let ry = (hh - r).max(0.0);
    let dx = (px - cx).abs() - rx;
    let dy = (py - cy).abs() - ry;
    let ax = dx.max(0.0);
    let ay = dy.max(0.0);
    let inside = dx.max(dy).min(0.0);
    let d = (ax * ax + ay * ay).sqrt() + inside - r;
    (0.5 - d).clamp(0.0, 1.0)
}

fn paste_art_rounded(img: &mut RgbaImage, art: &DynamicImage, x0: f32, y0: f32, size: f32, r: f32) {
    let s = size as u32;
    let tile = art.resize_to_fill(s, s, FilterType::Lanczos3).to_rgba8();
    let x1 = x0 + size;
    let y1 = y0 + size;
    for yy in 0..s {
        for xx in 0..s {
            let cov = rr_cov(x0 + xx as f32, y0 + yy as f32, x0, y0, x1, y1, r);
            if cov > 0.0 {
                let p = tile.get_pixel(xx, yy);
                blend_pixel(
                    img,
                    (x0 + xx as f32) as i64,
                    (y0 + yy as f32) as i64,
                    *p,
                    cov,
                );
            }
        }
    }
}

// ---------- text ----------

fn text_width(font: &FontArc, scale: PxScale, text: &str, tracking: f32) -> f32 {
    let sf = font.as_scaled(scale);
    let space = sf.h_advance(font.glyph_id(' '));
    let mut w = 0.0;
    let mut prev: Option<GlyphId> = None;
    for ch in text.chars() {
        if ch.is_control() {
            w += space + tracking;
            prev = None;
            continue;
        }
        let gid = font.glyph_id(ch);
        if gid.0 == 0 {
            w += space + tracking;
            prev = None;
            continue;
        }
        w += sf.h_advance(gid) + tracking;
        if let Some(p) = prev {
            w += sf.kern(p, gid);
        }
        prev = Some(gid);
    }
    w
}

#[allow(clippy::too_many_arguments)]
fn glyph_pass(
    img: &mut RgbaImage,
    font: &FontArc,
    scale: PxScale,
    text: &str,
    x: f32,
    baseline: f32,
    color: Rgba<u8>,
    tracking: f32,
    cov_mul: f32,
) {
    let sf = font.as_scaled(scale);
    let space = sf.h_advance(font.glyph_id(' '));
    let mut pen = x;
    let mut prev: Option<GlyphId> = None;
    for ch in text.chars() {
        if ch.is_control() {
            pen += space + tracking;
            prev = None;
            continue;
        }
        let gid = font.glyph_id(ch);
        if gid.0 == 0 {
            pen += space + tracking;
            prev = None;
            continue;
        }
        let g = gid.with_scale_and_position(scale, point(pen, baseline));
        if let Some(out) = font.outline_glyph(g) {
            let b = out.px_bounds();
            // `px_bounds` is in the same (absolute) space as the glyph position.
            let bx = b.min.x;
            let by = b.min.y;
            out.draw(|px, py, cov| {
                blend_pixel(
                    img,
                    (bx + px as f32) as i64,
                    (by + py as f32) as i64,
                    color,
                    cov * cov_mul,
                );
            });
        }
        pen += sf.h_advance(gid) + tracking;
        if let Some(p) = prev {
            pen += sf.kern(p, gid);
        }
        prev = Some(gid);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    img: &mut RgbaImage,
    font: &FontArc,
    scale: PxScale,
    text: &str,
    x: f32,
    baseline: f32,
    color: Rgba<u8>,
    tracking: f32,
) {
    glyph_pass(img, font, scale, text, x, baseline, color, tracking, 1.0);
}

/// Fits `text` into `max_width`: shrinks the scale (down to 60% of `base`,
/// never below 22 px), then ellipsizes if it still does not fit.
fn fit_text(
    font: &FontArc,
    base: f32,
    text: &str,
    tracking: f32,
    max_width: f32,
) -> (PxScale, String) {
    let base_scale = PxScale::from(base);
    if text_width(font, base_scale, text, tracking) <= max_width {
        return (base_scale, text.to_owned());
    }
    let min_size = (base * 0.6).max(22.0);
    let width = text_width(font, base_scale, text, tracking).max(1.0);
    let size = (base * max_width / width).max(min_size);
    let scale = PxScale::from(size);
    if text_width(font, scale, text, tracking) <= max_width {
        return (scale, text.to_owned());
    }

    let chars: Vec<char> = text.chars().collect();
    let mut end = chars.len();
    while end > 0 {
        let mut candidate: String = chars[..end].iter().collect();
        candidate = candidate.trim_end().to_owned();
        candidate.push('…');
        if text_width(font, scale, &candidate, tracking) <= max_width {
            return (scale, candidate);
        }
        end -= 1;
    }
    (scale, "…".to_owned())
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Picks a vibrant accent colour from the album art for the container bar.
/// Near-black/near-white pixels are ignored and saturated pixels weighted
/// more; very dark averages are lifted so the accent stays visible on dark
/// Discord containers.
fn accent_color(art: &DynamicImage) -> u32 {
    let tile = art.resize_to_fill(24, 24, FilterType::Triangle).to_rgb8();
    let mut sum = [0.0_f64; 3];
    let mut weight_sum = 0.0;
    for p in tile.pixels() {
        let [r, g, b] = p.0.map(f64::from);
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        if max < 12.0 || min > 245.0 {
            continue;
        }
        let sat = if max > 0.0 { (max - min) / max } else { 0.0 };
        let weight = 1.0 + 4.0 * sat;
        sum[0] += r * weight;
        sum[1] += g * weight;
        sum[2] += b * weight;
        weight_sum += weight;
    }
    if weight_sum == 0.0 {
        return PANEL_COLOR;
    }
    let mut rgb = [
        sum[0] / weight_sum,
        sum[1] / weight_sum,
        sum[2] / weight_sum,
    ];
    let peak = rgb[0].max(rgb[1]).max(rgb[2]);
    if peak > 0.0 && peak < 150.0 {
        let scale = 150.0 / peak;
        rgb = rgb.map(|channel| (channel * scale).min(255.0));
    }
    let [r, g, b] = rgb.map(|channel| channel.round().clamp(0.0, 255.0) as u32);
    (r << 16) | (g << 8) | b
}

// ---------- fonts ----------

struct Fonts {
    med: FontArc,
    semi: FontArc,
}

static FONTS: OnceLock<Fonts> = OnceLock::new();

fn fonts() -> &'static Fonts {
    FONTS.get_or_init(|| {
        let load = |bytes: &'static [u8]| {
            FontArc::try_from_slice(bytes).expect("bundled Inter font subset is valid")
        };
        Fonts {
            med: load(include_bytes!("../assets/fonts/inter_500.ttf")),
            semi: load(include_bytes!("../assets/fonts/inter_600.ttf")),
        }
    })
}

// ---------- backgrounds ----------

/// Heavily blurred album art: shrink to a tiny tile, then upscale smoothly.
fn blurred_bg(art: &DynamicImage, w: u32, h: u32) -> RgbaImage {
    let tiny = art.resize_to_fill(44, 25, FilterType::Lanczos3);
    let big = tiny.resize_to_fill(w, h, FilterType::CatmullRom);
    big.to_rgba8()
}

// ---------- card ----------

/// A track's pre-rendered Apple Music-style header banner (background +
/// album-art thumbnail + title/artist) and accent colour. Built once when
/// `!lyrics` starts live sync; the attachment itself is never swapped while
/// lines change.
pub struct LyricsCard {
    base: RgbaImage,
    accent: u32,
}

impl LyricsCard {
    /// Builds the static banner image and accent colour from album-art bytes
    /// and track metadata.
    pub fn new(art_bytes: &[u8], title: &str, artist: &str) -> Result<Self, String> {
        let art = image::load_from_memory(art_bytes)
            .map_err(|error| format!("could not decode album art: {error}"))?;
        let accent = accent_color(&art);
        let fnt = fonts();

        let mut base = blurred_bg(&art, WIDTH, HEIGHT);
        darken(&mut base, 0.5);
        vignette(&mut base, 0.35);
        scrim(&mut base, 0.12, 0.45, rgb(0x0a, 0x0d, 0x14));
        grain(&mut base, 2.0);

        // Header: rounded album-art thumbnail + title/artist.
        paste_art_rounded(&mut base, &art, 80.0, 64.0, 96.0, 18.0);

        let title = single_line(title);
        if !title.is_empty() {
            let (scale, fitted) = fit_text(&fnt.semi, 34.0, &title, -0.3, HEADER_TEXT_WIDTH);
            draw_text(
                &mut base,
                &fnt.semi,
                scale,
                &fitted,
                HEADER_TEXT_X,
                112.0,
                WHITE,
                -0.3,
            );
        }
        let artist = single_line(artist);
        if !artist.is_empty() {
            let (scale, fitted) = fit_text(&fnt.med, 25.0, &artist, 0.0, HEADER_TEXT_WIDTH);
            draw_text(
                &mut base,
                &fnt.med,
                scale,
                &fitted,
                HEADER_TEXT_X,
                150.0,
                DIM,
                0.0,
            );
        }

        Ok(Self { base, accent })
    }

    /// JPEG bytes for the static 1600x900 banner attachment.
    pub fn banner_jpeg(&self) -> Result<Vec<u8>, String> {
        let rgb = DynamicImage::ImageRgba8(self.base.clone()).into_rgb8();
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
            .encode_image(&rgb)
            .map_err(|error| format!("could not encode lyrics banner: {error}"))?;
        Ok(out)
    }

    /// Vibrant accent colour sampled from the album art, for the container.
    pub fn accent(&self) -> u32 {
        self.accent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_art() -> Vec<u8> {
        let art = RgbaImage::from_fn(64, 64, |x, y| {
            Rgba([(x * 4) as u8, (y * 4) as u8, 0x80, 255])
        });
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, 90)
            .encode_image(&art)
            .unwrap();
        bytes
    }

    #[test]
    fn renders_banner_jpeg_and_accent_for_long_metadata() {
        let card =
            LyricsCard::new(&sample_art(), &"Very Long Title ".repeat(20), "Artist").unwrap();
        let jpeg = card.banner_jpeg().unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert!(jpeg.len() > 5_000);
        // The sample has blue in it, so the accent should not fall back to the
        // plain blurple panel colour.
        assert_ne!(card.accent(), PANEL_COLOR);
    }
}

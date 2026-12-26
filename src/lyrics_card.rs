//! Apple Music-style lyric cards, rendered in-process and posted as an image
//! attachment by `!lyrics`.
//!
//! The card is built in two steps so live sync stays cheap: [`LyricsCard::new`]
//! decodes the album art and paints the static base (blurred/darkened art
//! background, header with rounded thumbnail, title and artist), caching it
//! for the whole track. Each frame copies that base and draws only the lyric
//! window and progress line.
//!
//! Live sync uses [`LyricsCard::render_animation`]: the whole upcoming lyric
//! sequence is encoded into one animated WebP (one frame per line, timed to
//! the song), so Discord plays the line changes locally without replacing the
//! attachment — and without the loading flash every attachment swap causes.
//! [`LyricsCard::render`] produces a single static JPEG frame for pauses and
//! fallbacks.
//!
//! Rendering is pure Rust (`image` + `ab_glyph` + `webp-animation`) with Inter
//! TTF subsets bundled under `assets/fonts/`, so the runtime container needs
//! no fonts.

use std::sync::OnceLock;
use std::time::Duration;

use ab_glyph::{Font, FontArc, GlyphId, PxScale, ScaleFont, point};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, Rgba, RgbaImage};
use webp_animation::{AnimParams, ColorMode, Encoder, EncoderOptions, EncodingConfig};

use crate::commands::controls::fmt_time;

/// Card dimensions (16:9, matching what Discord displays inline).
const WIDTH: u32 = 1600;
const HEIGHT: u32 = 900;
/// JPEG quality for the static card (pauses and fallbacks).
const JPEG_QUALITY: u8 = 82;
/// Lossy WebP quality for the animated card.
const WEBP_QUALITY: f32 = 82.0;
/// How long the final animation frame is held before the animation ends. The
/// client keeps the final frame on screen afterwards, so this only needs to
/// cover any pause at the very end of the track.
const FINAL_FRAME_HOLD: Duration = Duration::from_secs(60);
/// Widest a lyric line may be before it is shrunk, then ellipsized.
const MAX_LINE_WIDTH: f32 = 1360.0;
/// Widest the header title/artist may be before they are shrunk.
const HEADER_TEXT_X: f32 = 200.0;
const HEADER_TEXT_WIDTH: f32 = 1320.0;

const WHITE: Rgba<u8> = Rgba([255, 255, 255, 255]);
const BLACK: Rgba<u8> = Rgba([0, 0, 0, 255]);
const DIM: Rgba<u8> = Rgba([0xb2, 0xb9, 0xc4, 255]);
const FAINT: Rgba<u8> = Rgba([0x74, 0x7c, 0x8a, 255]);
const TRACK: Rgba<u8> = Rgba([0x44, 0x4b, 0x5a, 255]);
const TIME: Rgba<u8> = Rgba([0xc3, 0xc9, 0xd4, 255]);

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

#[allow(clippy::too_many_arguments)]
fn rr_fill(
    img: &mut RgbaImage,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    r: f32,
    color: Rgba<u8>,
    alpha: f32,
) {
    let iw = img.width() as i32;
    let ih = img.height() as i32;
    let ix0 = ((x0.floor() as i32) - 1).max(0) as u32;
    let ix1 = ((x1.ceil() as i32) + 1).min(iw) as u32;
    let iy0 = ((y0.floor() as i32) - 1).max(0) as u32;
    let iy1 = ((y1.ceil() as i32) + 1).min(ih) as u32;
    for yy in iy0..iy1 {
        for xx in ix0..ix1 {
            let cov = rr_cov(xx as f32, yy as f32, x0, y0, x1, y1, r) * alpha;
            if cov > 0.0 {
                blend_pixel(img, xx as i64, yy as i64, color, cov);
            }
        }
    }
}

fn circle(img: &mut RgbaImage, cx: f32, cy: f32, r: f32, color: Rgba<u8>) {
    let rad = (r + 1.5) as i32;
    for dy in -rad..=rad {
        for dx in -rad..=rad {
            let d = ((dx * dx + dy * dy) as f32).sqrt();
            let cov = (r + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(
                    img,
                    (cx + dx as f32) as i64,
                    (cy + dy as f32) as i64,
                    color,
                    cov,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_progress(
    img: &mut RgbaImage,
    x0: f32,
    y: f32,
    x1: f32,
    h: f32,
    frac: f32,
    track: Rgba<u8>,
    fill: Rgba<u8>,
) {
    rr_fill(img, x0, y - h / 2.0, x1, y + h / 2.0, h / 2.0, track, 1.0);
    let fw = ((x1 - x0) * frac.clamp(0.0, 1.0)).max(h);
    rr_fill(
        img,
        x0,
        y - h / 2.0,
        x0 + fw,
        y + h / 2.0,
        h / 2.0,
        fill,
        1.0,
    );
    circle(img, x0 + fw, y, h * 0.9, fill);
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
    shadow: Option<(f32, f32, Rgba<u8>)>,
) {
    if let Some((sx, sy, sc)) = shadow {
        glyph_pass(
            img,
            font,
            scale,
            text,
            x + sx,
            baseline + sy,
            sc,
            tracking,
            0.7,
        );
    }
    glyph_pass(img, font, scale, text, x, baseline, color, tracking, 1.0);
}

#[allow(clippy::too_many_arguments)]
fn draw_text_center(
    img: &mut RgbaImage,
    font: &FontArc,
    scale: PxScale,
    text: &str,
    cx: f32,
    baseline: f32,
    color: Rgba<u8>,
    tracking: f32,
    shadow: Option<(f32, f32, Rgba<u8>)>,
) {
    let w = text_width(font, scale, text, tracking);
    draw_text(
        img,
        font,
        scale,
        text,
        cx - w / 2.0,
        baseline,
        color,
        tracking,
        shadow,
    );
}

fn draw_text_right(
    img: &mut RgbaImage,
    font: &FontArc,
    scale: PxScale,
    text: &str,
    right: f32,
    baseline: f32,
    color: Rgba<u8>,
) {
    let w = text_width(font, scale, text, 0.0);
    draw_text(
        img,
        font,
        scale,
        text,
        right - w,
        baseline,
        color,
        0.0,
        None,
    );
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

// ---------- fonts ----------

struct Fonts {
    reg: FontArc,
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
            reg: load(include_bytes!("../assets/fonts/inter_400.ttf")),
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

/// A track's pre-rendered card base (background + header). Cheap to clone per
/// line, and safe to share between the render task and the sync loop.
pub struct LyricsCard {
    base: RgbaImage,
}

impl LyricsCard {
    /// Builds the static base card from album-art bytes and track metadata.
    pub fn new(art_bytes: &[u8], title: &str, artist: &str) -> Result<Self, String> {
        let art = image::load_from_memory(art_bytes)
            .map_err(|error| format!("could not decode album art: {error}"))?;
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
                None,
            );
        }
        let artist = single_line(artist);
        if !artist.is_empty() {
            let (scale, fitted) = fit_text(&fnt.reg, 25.0, &artist, 0.0, HEADER_TEXT_WIDTH);
            draw_text(
                &mut base,
                &fnt.reg,
                scale,
                &fitted,
                HEADER_TEXT_X,
                150.0,
                DIM,
                0.0,
                None,
            );
        }

        Ok(Self { base })
    }

    /// Paints one card frame: the lyric window around `index`, plus the
    /// progress capsule and elapsed/total times.
    fn frame_image(
        &self,
        lines: &[(Duration, String)],
        index: Option<usize>,
        position: Duration,
        total: Option<Duration>,
    ) -> RgbaImage {
        let fnt = fonts();
        let mut img = self.base.clone();
        let cx = img.width() as f32 / 2.0;

        // Lyric window: previous two, current, next two. Surrounding lines are
        // dimmed; the current line is larger, bold white and drop-shadowed.
        match index {
            Some(i) => {
                if let Some(line) = i.checked_sub(2).and_then(|j| lines.get(j)) {
                    draw_lyric(&mut img, &fnt.med, 40.0, line, 270.0, cx, FAINT, 0.0, None);
                }
                if let Some(line) = i.checked_sub(1).and_then(|j| lines.get(j)) {
                    draw_lyric(&mut img, &fnt.med, 46.0, line, 382.0, cx, DIM, 0.0, None);
                }
                if let Some(line) = lines.get(i) {
                    draw_lyric(
                        &mut img,
                        &fnt.semi,
                        62.0,
                        line,
                        502.0,
                        cx,
                        WHITE,
                        -0.4,
                        Some((0.0, 5.0, BLACK)),
                    );
                }
                if let Some(line) = lines.get(i + 1) {
                    draw_lyric(&mut img, &fnt.med, 46.0, line, 622.0, cx, DIM, 0.0, None);
                }
                if let Some(line) = lines.get(i + 2) {
                    draw_lyric(&mut img, &fnt.med, 40.0, line, 734.0, cx, FAINT, 0.0, None);
                }
            }
            // Intro: the opening lines are waiting, all dimmed.
            None => {
                if let Some(line) = lines.first() {
                    draw_lyric(&mut img, &fnt.med, 46.0, line, 502.0, cx, DIM, 0.0, None);
                }
                if let Some(line) = lines.get(1) {
                    draw_lyric(&mut img, &fnt.med, 46.0, line, 622.0, cx, DIM, 0.0, None);
                }
                if let Some(line) = lines.get(2) {
                    draw_lyric(&mut img, &fnt.med, 40.0, line, 734.0, cx, FAINT, 0.0, None);
                }
            }
        }

        // Progress capsule + times below.
        let left = 80.0;
        let right = img.width() as f32 - 80.0;
        let elapsed = fmt_time(position);
        draw_text(
            &mut img,
            &fnt.reg,
            PxScale::from(18.0),
            &elapsed,
            left,
            858.0,
            TIME,
            0.0,
            None,
        );
        if let Some(total) = total {
            let secs = total.as_secs_f64().max(1.0);
            let frac = (position.as_secs_f64() / secs).clamp(0.0, 1.0) as f32;
            draw_progress(&mut img, left, 812.0, right, 4.0, frac, TRACK, WHITE);
            let total = fmt_time(total);
            draw_text_right(
                &mut img,
                &fnt.reg,
                PxScale::from(18.0),
                &total,
                right,
                858.0,
                TIME,
            );
        }
        img
    }

    /// Renders one frame of the card as JPEG bytes (used while paused and as
    /// the fallback when animation cannot be built).
    pub fn render(
        &self,
        lines: &[(Duration, String)],
        index: Option<usize>,
        position: Duration,
        total: Option<Duration>,
    ) -> Result<Vec<u8>, String> {
        let img = self.frame_image(lines, index, position, total);
        let rgb = DynamicImage::ImageRgba8(img).into_rgb8();
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY)
            .encode_image(&rgb)
            .map_err(|error| format!("could not encode lyrics card: {error}"))?;
        Ok(out)
    }

    /// Renders the whole upcoming lyric sequence as one animated WebP, with
    /// frame 0 showing the line at `start_position` and each later line
    /// appearing at its timestamp relative to it. The animation plays once and
    /// then holds its final frame.
    pub fn render_animation(
        &self,
        lines: &[(Duration, String)],
        start_position: Duration,
        total: Option<Duration>,
    ) -> Result<Vec<u8>, String> {
        let plan = animation_plan(lines, start_position);
        let last_ts = plan.last().map_or(0, |(ts, _, _)| *ts);
        let config = EncodingConfig::new_lossy(WEBP_QUALITY);
        let options = EncoderOptions {
            anim_params: AnimParams { loop_count: 1 },
            color_mode: ColorMode::Rgb,
            encoding_config: Some(config),
            ..Default::default()
        };
        let mut encoder = Encoder::new_with_options((WIDTH, HEIGHT), options)
            .map_err(|error| format!("could not start lyrics animation: {error}"))?;
        for (ts_ms, index, position) in plan {
            let img = self.frame_image(lines, index, position, total);
            let rgb = DynamicImage::ImageRgba8(img).into_rgb8();
            encoder
                .add_frame(rgb.as_raw(), ts_ms)
                .map_err(|error| format!("could not encode lyrics animation: {error}"))?;
        }
        let hold = millis(FINAL_FRAME_HOLD).min(i64::from(i32::MAX)) as i32;
        let data = encoder
            .finalize(last_ts.saturating_add(hold))
            .map_err(|error| format!("could not finish lyrics animation: {error}"))?;
        Ok(data.as_ref().to_vec())
    }
}

fn millis(duration: Duration) -> i64 {
    duration.as_millis().min(i64::MAX as u128) as i64
}

/// Index of the line playing at `position`: the last line whose timestamp is
/// at or before it. `None` while the intro hasn't reached the first line.
fn line_index(lines: &[(Duration, String)], position: Duration) -> Option<usize> {
    lines
        .partition_point(|(at, _)| *at <= position)
        .checked_sub(1)
}

/// Frames needed for an animation starting at `start_position`.
pub fn animation_frame_count(lines: &[(Duration, String)], start_position: Duration) -> usize {
    animation_plan(lines, start_position).len()
}

/// (offset from animation start in ms, line index, progress-bar position) for
/// each distinct frame of the animation. Lines sharing a timestamp collapse to
/// the last one (matching [`line_index`]).
fn animation_plan(
    lines: &[(Duration, String)],
    start_position: Duration,
) -> Vec<(i32, Option<usize>, Duration)> {
    let start_index = line_index(lines, start_position);
    let mut plan: Vec<(i64, Option<usize>, Duration)> = vec![(0, start_index, start_position)];
    let mut cursor = match start_index {
        Some(index) => index + 1,
        None => 0,
    };
    while cursor < lines.len() {
        let at = lines[cursor].0;
        let mut last = cursor;
        while last + 1 < lines.len() && lines[last + 1].0 == at {
            last += 1;
        }
        if at > start_position {
            let offset = millis(at - start_position);
            let frame = (offset, Some(last), at);
            if let Some(previous) = plan.last_mut() {
                if offset <= previous.0 {
                    // Millisecond rounding collided with the previous frame;
                    // keep the later state at that timestamp.
                    *previous = frame;
                } else {
                    plan.push(frame);
                }
            } else {
                plan.push(frame);
            }
        }
        cursor = last + 1;
    }
    plan.into_iter()
        .map(|(ms, index, position)| (ms.clamp(0, i64::from(i32::MAX)) as i32, index, position))
        .collect()
}

/// Shifts every frame transition of an animated WebP by `delta_ms` (positive
/// delays, negative advances). Positive shifts extend the first frame's
/// duration; negative shifts trim frame durations from the start (keeping each
/// at least 1 ms), which fast-forwards past frames whose time has already
/// passed while preserving the timing of all later frames. Returns `false` if
/// the file is not an animated WebP or cannot absorb the shift.
pub fn shift_animation_frames(webp: &mut [u8], delta_ms: i64) -> bool {
    if webp.len() < 12 || &webp[..4] != b"RIFF" || &webp[8..12] != b"WEBP" {
        return false;
    }
    // ANMF header: x(3), y(3), width-1(3), height-1(3), duration(3), flags(1),
    // followed by the frame bitstream. Frames are collected in display order.
    let mut durations: Vec<usize> = Vec::new();
    let mut offset = 12usize;
    while offset + 8 <= webp.len() {
        let size = u32::from_le_bytes([
            webp[offset + 4],
            webp[offset + 5],
            webp[offset + 6],
            webp[offset + 7],
        ]) as usize;
        let data = offset + 8;
        let Some(end) = data.checked_add(size) else {
            return false;
        };
        if end > webp.len() {
            return false;
        }
        if &webp[offset..offset + 4] == b"ANMF" {
            if size < 16 {
                return false;
            }
            durations.push(data + 12);
        }
        // Chunks are padded to an even size.
        offset = end + (size & 1);
    }
    if durations.is_empty() {
        return false;
    }
    let read_duration = |webp: &[u8], at: usize| -> i64 {
        i64::from(webp[at]) | (i64::from(webp[at + 1]) << 8) | (i64::from(webp[at + 2]) << 16)
    };
    let write_duration = |webp: &mut [u8], at: usize, value: i64| {
        webp[at] = value as u8;
        webp[at + 1] = (value >> 8) as u8;
        webp[at + 2] = (value >> 16) as u8;
    };

    if delta_ms >= 0 {
        // Extend the first frame; spill into later frames if one duration
        // would exceed the 24-bit field.
        let mut remaining = delta_ms;
        for &at in &durations {
            let current = read_duration(webp, at);
            let add = remaining.min(0x00ff_ffff - current);
            if add > 0 {
                write_duration(webp, at, current + add);
                remaining -= add;
            }
            if remaining == 0 {
                return true;
            }
        }
        return false;
    }

    // Advancing: trim durations from the start, validating first so a failed
    // shift leaves the file untouched.
    let mut remaining = -delta_ms;
    let trimmable: i64 = durations
        .iter()
        .map(|&at| read_duration(webp, at) - 1)
        .sum();
    if remaining > trimmable {
        return false;
    }
    for &at in &durations {
        let current = read_duration(webp, at);
        let trim = remaining.min(current - 1);
        if trim > 0 {
            write_duration(webp, at, current - trim);
            remaining -= trim;
        }
        if remaining == 0 {
            break;
        }
    }
    true
}

/// Draws one lyric line centered at `cx`, shrinking (then ellipsizing) to fit
/// the card width.
#[allow(clippy::too_many_arguments)]
fn draw_lyric(
    img: &mut RgbaImage,
    font: &FontArc,
    size: f32,
    line: &(Duration, String),
    baseline: f32,
    cx: f32,
    color: Rgba<u8>,
    tracking: f32,
    shadow: Option<(f32, f32, Rgba<u8>)>,
) {
    let text = single_line(&line.1);
    if text.is_empty() {
        return;
    }
    let (scale, fitted) = fit_text(font, size, &text, tracking, MAX_LINE_WIDTH);
    draw_text_center(
        img, font, scale, &fitted, cx, baseline, color, tracking, shadow,
    );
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
    fn renders_jpeg_card_for_all_line_states() {
        let card = LyricsCard::new(&sample_art(), "Bohemian Rhapsody", "Queen").unwrap();
        let lines: Vec<(Duration, String)> = vec![
            (Duration::from_secs(10), "Is this the real life?".to_owned()),
            (Duration::from_secs(20), "Is this just fantasy?".to_owned()),
            (Duration::from_secs(30), "Caught in a landslide".to_owned()),
            (Duration::from_secs(40), "No escape from reality".to_owned()),
            (Duration::from_secs(50), "Open your eyes".to_owned()),
        ];
        for index in [None, Some(0), Some(2), Some(4)] {
            let jpeg = card
                .render(
                    &lines,
                    index,
                    Duration::from_secs(157),
                    Some(Duration::from_secs(355)),
                )
                .unwrap();
            assert_eq!(&jpeg[..2], &[0xFF, 0xD8], "index {index:?} should be JPEG");
            assert!(jpeg.len() > 5_000);
        }
        // Unknown duration still renders (no progress capsule).
        assert!(
            card.render(&lines, Some(1), Duration::from_secs(5), None)
                .is_ok()
        );
    }

    #[test]
    fn renders_timed_webp_animation_and_shifts_first_frame() {
        use webp_animation::Decoder;

        let card = LyricsCard::new(&sample_art(), "Song", "Artist").unwrap();
        let lines = vec![
            (Duration::from_secs(10), "One".to_owned()),
            (Duration::from_secs(13), "Two".to_owned()),
            (Duration::from_secs(13), "Two B".to_owned()),
            (Duration::from_secs(16), "Three".to_owned()),
        ];
        let start = Duration::from_secs(11);
        let plan = animation_plan(&lines, start);
        assert_eq!(
            plan.iter()
                .map(|(ts, index, _)| (*ts, *index))
                .collect::<Vec<_>>(),
            vec![(0, Some(0)), (2000, Some(2)), (5000, Some(3))]
        );
        assert_eq!(animation_frame_count(&lines, start), plan.len());

        let webp = card
            .render_animation(&lines, start, Some(Duration::from_secs(20)))
            .unwrap();
        assert_eq!(&webp[..4], b"RIFF");
        assert_eq!(&webp[8..12], b"WEBP");
        let timestamps: Vec<i32> = Decoder::new(&webp)
            .unwrap()
            .into_iter()
            .map(|frame| frame.timestamp())
            .collect();
        assert_eq!(timestamps, vec![2000, 5000, 5000 + 60_000]);

        let mut shifted = webp.clone();
        assert!(shift_animation_frames(&mut shifted, -500));
        let shifted_timestamps: Vec<i32> = Decoder::new(&shifted)
            .unwrap()
            .into_iter()
            .map(|frame| frame.timestamp())
            .collect();
        assert_eq!(shifted_timestamps, vec![1500, 4500, 4500 + 60_000]);

        assert!(shift_animation_frames(&mut shifted, -2000));
        let fast_forward: Vec<i32> = Decoder::new(&shifted)
            .unwrap()
            .into_iter()
            .map(|frame| frame.timestamp())
            .collect();
        // The first frame is clamped to 1 ms and the rest of the advance is
        // taken from the second frame, keeping the final frame aligned.
        assert_eq!(fast_forward, vec![1, 2500, 2500 + 60_000]);

        let mut broken = webp;
        assert!(!shift_animation_frames(&mut broken, -10_000_000));
        assert!(!shift_animation_frames(&mut [0u8; 16], 100));
    }

    #[test]
    fn long_lines_shrink_then_ellipsize() {
        let card =
            LyricsCard::new(&sample_art(), &"Very Long Title ".repeat(20), "Artist").unwrap();
        let lines = vec![
            (
                Duration::from_secs(1),
                "word ".repeat(120).trim().to_owned(),
            ),
            (
                Duration::from_secs(2),
                "a very long lyric line that still has to fit inside the card width somehow"
                    .to_owned(),
            ),
        ];
        let jpeg = card
            .render(
                &lines,
                Some(0),
                Duration::from_secs(1),
                Some(Duration::from_secs(2)),
            )
            .unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    }
}

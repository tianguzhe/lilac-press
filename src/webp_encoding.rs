use std::{borrow::Cow, collections::HashSet, io::Cursor};

use image::{DynamicImage, RgbImage, RgbaImage};
use image_webp::{ColorType, WebPDecoder, WebPEncoder};
use webp_lossy::{Config, Encoder, Picture, Yuv420Buf};
use webp_rust::encoder::{LosslessEncodingConfig, encode_lossless_rgba_to_webp_with_config};

#[path = "webp_alpha.rs"]
mod alpha;

const MIN_OPTIMIZED_LOSSLESS_PIXELS: u64 = 256;
const LARGE_LOSSLESS_PIXELS: u64 = 4_000_000;

// Rec. 601 studio-range RGB -> Y'CbCr matrix scaled by 2^16 (matches webp-lossy & RFC 9649).
const YR: i32 = 16829;
const YG: i32 = 33039;
const YB: i32 = 6416;
const UR: i32 = -9714;
const UG: i32 = -19070;
const UB: i32 = 28784;
const VR: i32 = 28784;
const VG: i32 = -24103;
const VB: i32 = -4681;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Balanced,
    Smaller,
}

impl Quality {
    pub const OPTIONS: [(Self, &'static str, &'static str); 2] = [
        (Self::Balanced, "均衡", "保留更多细节"),
        (Self::Smaller, "更小", "优先缩小体积"),
    ];

    fn limits(self) -> QualityLimits {
        match self {
            Self::Balanced => QualityLimits {
                steps: [75, 84, 95],
                mean_limit: 8.0,
                local_limit: 24,
                dark_error_limit: 9,
                dark_step_limit: 6,
            },
            Self::Smaller => QualityLimits {
                steps: [60, 74, 84],
                mean_limit: 10.0,
                local_limit: 29,
                dark_error_limit: 11,
                dark_step_limit: 7,
            },
        }
    }

    fn method(self) -> u8 {
        match self {
            // Balanced favors throughput; Smaller keeps method 3 for substantially smaller q=60 photos.
            Self::Balanced => 2,
            Self::Smaller => 3,
        }
    }

    fn sns_strength(self) -> u8 {
        match self {
            Self::Balanced => 55,
            Self::Smaller => 60,
        }
    }

    fn lossless_z_level(self, width: u32, height: u32, packed_palette: bool) -> u8 {
        if packed_palette {
            // Exact <=16-color images pack to 1/2/4-bit VP8L palettes; z_level=1 skips
            // heavy global cross-color/predictor searches with ~3.5x speedup and ~0% size cost.
            return 1;
        }
        if u64::from(width).saturating_mul(u64::from(height)) > LARGE_LOSSLESS_PIXELS {
            return 1;
        }
        // z_level=2 enables predictor, color cache, and meta-Huffman; higher levels double runtime
        // for <3% marginal gain.
        match self {
            Self::Balanced | Self::Smaller => 2,
        }
    }
}

#[derive(Clone, Copy)]
struct QualityLimits {
    steps: [u8; 3],
    mean_limit: f32,
    local_limit: u8,
    dark_error_limit: u16,
    dark_step_limit: i16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Lossless,
    NearLossless,
    Lossy(u8),
}

pub struct Encoding {
    pub data: Vec<u8>,
    pub mode: Mode,
}

#[derive(Clone, Copy)]
pub struct CompressOptions {
    pub preset: Quality,
    pub source_bytes: Option<u64>,
    pub must_shrink: bool,
    pub source_is_lossy: bool,
}

/// Borrowed raw pixel view supporting both RGB8 (3 bpp) and RGBA8 (4 bpp, either opaque or
/// transparent) without redundant RGBA8 -> RGB8 -> RGBA8 round-trip copies.
#[derive(Clone, Copy)]
struct PixelView<'a> {
    raw: &'a [u8],
    width: u32,
    height: u32,
    channels: usize,
    has_transparency: bool,
}

impl<'a> PixelView<'a> {
    fn from_rgb(img: &'a RgbImage) -> Self {
        Self {
            raw: img.as_raw(),
            width: img.width(),
            height: img.height(),
            channels: 3,
            has_transparency: false,
        }
    }

    fn from_rgba(img: &'a RgbaImage, has_transparency: bool) -> Self {
        Self {
            raw: img.as_raw(),
            width: img.width(),
            height: img.height(),
            channels: 4,
            has_transparency,
        }
    }

    #[inline(always)]
    fn dimensions(self) -> (u32, u32) {
        (self.width, self.height)
    }

    #[inline(always)]
    fn pixel_rgba(self, x: u32, y: u32) -> [u8; 4] {
        let idx = (y as usize * self.width as usize + x as usize) * self.channels;
        if self.channels == 4 {
            [
                self.raw[idx],
                self.raw[idx + 1],
                self.raw[idx + 2],
                self.raw[idx + 3],
            ]
        } else {
            [self.raw[idx], self.raw[idx + 1], self.raw[idx + 2], 255]
        }
    }

    fn color_type(self) -> ColorType {
        if self.has_transparency {
            ColorType::Rgba8
        } else {
            ColorType::Rgb8
        }
    }
}

enum OwnedPixels {
    Rgb(RgbImage),
    Rgba {
        image: RgbaImage,
        has_transparency: bool,
    },
}

impl OwnedPixels {
    fn view(&self) -> PixelView<'_> {
        match self {
            Self::Rgb(img) => PixelView::from_rgb(img),
            Self::Rgba {
                image,
                has_transparency,
            } => PixelView::from_rgba(image, *has_transparency),
        }
    }

    fn quantize_near_lossless(&mut self) {
        match self {
            Self::Rgb(img) => quantize_near_lossless_rgb(img.as_mut()),
            Self::Rgba { image, .. } => quantize_near_lossless_rgba(image.as_mut()),
        }
    }

    fn clone_quantized_near_lossless(&self) -> Self {
        match self {
            Self::Rgb(img) => {
                let mut cloned = img.clone();
                quantize_near_lossless_rgb(cloned.as_mut());
                Self::Rgb(cloned)
            }
            Self::Rgba {
                image,
                has_transparency,
            } => {
                let mut cloned = image.clone();
                quantize_near_lossless_rgba(cloned.as_mut());
                Self::Rgba {
                    image: cloned,
                    has_transparency: *has_transparency,
                }
            }
        }
    }
}

pub fn compress(
    image: DynamicImage,
    profile: Option<&[u8]>,
    options: CompressOptions,
) -> Result<Encoding, String> {
    let preset = options.preset;
    let mut pixels = if image.color().has_alpha() {
        let rgba = image.into_rgba8();
        let has_transparency = rgba
            .as_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] != 255);
        OwnedPixels::Rgba {
            image: rgba,
            has_transparency,
        }
    } else {
        OwnedPixels::Rgb(image.into_rgb8())
    };

    let view = pixels.view();
    if view.width.max(view.height) > 16_383 {
        return encode_lossless(view, profile, Mode::Lossless, preset);
    }

    if view.has_transparency {
        // Keep exact colors for solid artwork and masks.
        let mut visible_colors = view
            .raw
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[3] != 0)
            .map(|pixel| [pixel[0], pixel[1], pixel[2]]);
        let solid_color = visible_colors
            .next()
            .is_none_or(|first| visible_colors.all(|color| color == first));
        if solid_color {
            return encode_lossless(view, profile, Mode::Lossless, preset);
        }
    }

    let analysis = analyze_smoothness(view);
    let smooth = analysis.decision;

    match smooth {
        Some(SmoothDecision::Protected(mode)) => {
            if mode == Mode::NearLossless {
                pixels.quantize_near_lossless();
            }
            return encode_lossless(pixels.view(), profile, mode, preset);
        }
        Some(SmoothDecision::PreferLossless(mode))
            // Lossy sources (e.g. white-background JPEG screenshots) carry DCT noise that
            // bloats lossless WebP. Prefer lossy when quality checks pass.
            if !options.source_is_lossy =>
        {
            let lossless = if mode == Mode::NearLossless {
                let quantized = pixels.clone_quantized_near_lossless();
                encode_lossless(quantized.view(), profile, mode, preset)?
            } else {
                encode_lossless(view, profile, mode, preset)?
            };
            let pixel_count = u64::from(view.width).saturating_mul(u64::from(view.height));
            let grew_over_source = options
                .source_bytes
                .is_some_and(|size| lossless.data.len() as u64 >= size);
            // Accept lossless directly only when it shrank below source and is genuinely compact
            // (<=2 KB or <=0.25 bpp, typical of crisp UI/table screenshots and flat icons).
            // Shaded icons/graphics above 0.25 bpp (e.g. 1024x1024 glossy app icons) also race
            // against lossy + lossless alpha so they don't get stuck in bloated lossless output.
            let compact_lossless = lossless.data.len() <= 2048
                || (lossless.data.len() as u64).saturating_mul(32) <= pixel_count;
            if !grew_over_source && compact_lossless {
                return Ok(lossless);
            }
            if let LossyOutcome::Selected(candidate) = try_lossy(view, profile, options)?
                && candidate.data.len() < lossless.data.len()
            {
                return Ok(candidate);
            }
            return Ok(lossless);
        }
        Some(SmoothDecision::PreferLossless(_)) | None => {}
    }

    match try_lossy(view, profile, options)? {
        LossyOutcome::Selected(candidate) => return Ok(candidate),
        LossyOutcome::TooLarge(smallest)
            if options.must_shrink && (smooth.is_none() || view.has_transparency) =>
        {
            // For complex images where even the lowered-quality lossy attempt cannot fit
            // under source_bytes, lossless WebP will be far larger; return immediately so the
            // caller skips without wasting seconds encoding a huge lossless image.
            return Ok(smallest);
        }
        LossyOutcome::QualityFailed | LossyOutcome::TooLarge(_) => {}
    }
    encode_lossless(view, profile, Mode::Lossless, preset)
}

fn quantize_near_lossless_rgb(bytes: &mut [u8]) {
    // Reduce variation by one RGB level without chroma subsampling.
    // Preserve the white endpoint of ramps and solid backgrounds.
    for value in bytes {
        if *value != 255 {
            *value = (*value + 1) & !1;
        }
    }
}

fn quantize_near_lossless_rgba(bytes: &mut [u8]) {
    // Preserve alpha exactly while quantizing RGB by one level.
    for pixel in bytes.as_chunks_mut::<4>().0 {
        for value in &mut pixel[..3] {
            if *value != 255 {
                *value = (*value + 1) & !1;
            }
        }
    }
}

/// Prepared 4:2:0 YUV planes computed once per image before lossy quality search.
struct PreparedYuv {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

/// Converts RGB8 or RGBA8 to Rec. 601 studio-range 4:2:0 YUV planes once.
///
/// For transparent RGBA images, boundary 2x2 chroma blocks average ONLY visible pixels
/// (eliminating dark/dirty halos even on diagonal transparent corners), and fully transparent
/// macroblocks/chroma blocks are filled smoothly to minimize VP8 AC bitrate.
fn prepare_yuv420(view: PixelView<'_>) -> PreparedYuv {
    let w = view.width as usize;
    let h = view.height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    let bpp = view.channels;
    let stride = w * bpp;
    let data = view.raw;

    let mut y_plane = vec![0u8; w * h];
    let mut u_plane = vec![0u8; cw * ch];
    let mut v_plane = vec![0u8; cw * ch];

    for (src, dst) in data
        .chunks_exact(stride)
        .take(h)
        .zip(y_plane.chunks_exact_mut(w))
    {
        for (p, y_out) in src.chunks_exact(bpp).zip(dst.iter_mut()) {
            let (rr, gg, bb) = (i32::from(p[0]), i32::from(p[1]), i32::from(p[2]));
            *y_out = ((YR * rr + YG * gg + YB * bb + (16 << 16) + (1 << 15)) >> 16) as u8;
        }
    }

    let off = (128 << 18) + (1 << 17);
    if !view.has_transparency {
        for r in 0..ch {
            let row0 = &data[(2 * r) * stride..(2 * r) * stride + stride];
            let y1 = (2 * r + 1).min(h - 1);
            let row1 = &data[y1 * stride..y1 * stride + stride];
            let us = &mut u_plane[r * cw..r * cw + cw];
            let vs = &mut v_plane[r * cw..r * cw + cw];
            for c in 0..cw {
                let x0 = 2 * c * bpp;
                let x1 = (2 * c + 1).min(w - 1) * bpp;
                let sr = i32::from(row0[x0])
                    + i32::from(row0[x1])
                    + i32::from(row1[x0])
                    + i32::from(row1[x1]);
                let sg = i32::from(row0[x0 + 1])
                    + i32::from(row0[x1 + 1])
                    + i32::from(row1[x0 + 1])
                    + i32::from(row1[x1 + 1]);
                let sb = i32::from(row0[x0 + 2])
                    + i32::from(row0[x1 + 2])
                    + i32::from(row1[x0 + 2])
                    + i32::from(row1[x1 + 2]);
                us[c] = ((UR * sr + UG * sg + UB * sb + off) >> 18).clamp(0, 255) as u8;
                vs[c] = ((VR * sr + VG * sg + VB * sb + off) >> 18).clamp(0, 255) as u8;
            }
        }
        return PreparedYuv {
            y: y_plane,
            u: u_plane,
            v: v_plane,
        };
    }

    // Transparent RGBA: average only visible pixels inside each 2x2 chroma block.
    let mut hidden_chroma = vec![false; cw * ch];
    for r in 0..ch {
        let row0 = &data[(2 * r) * stride..(2 * r) * stride + stride];
        let y1 = (2 * r + 1).min(h - 1);
        let row1 = &data[y1 * stride..y1 * stride + stride];
        let us = &mut u_plane[r * cw..r * cw + cw];
        let vs = &mut v_plane[r * cw..r * cw + cw];
        let hc = &mut hidden_chroma[r * cw..r * cw + cw];
        for c in 0..cw {
            let x0 = 2 * c * 4;
            let x1 = (2 * c + 1).min(w - 1) * 4;
            let corners = [
                &row0[x0..x0 + 4],
                &row0[x1..x1 + 4],
                &row1[x0..x0 + 4],
                &row1[x1..x1 + 4],
            ];
            let mut sr = 0i32;
            let mut sg = 0i32;
            let mut sb = 0i32;
            let mut vis = 0i32;
            for p in corners {
                if p[3] != 0 {
                    sr += i32::from(p[0]);
                    sg += i32::from(p[1]);
                    sb += i32::from(p[2]);
                    vis += 1;
                }
            }
            if vis == 0 {
                hc[c] = true;
            } else {
                if vis != 4 {
                    sr = (sr * 4 + vis / 2) / vis;
                    sg = (sg * 4 + vis / 2) / vis;
                    sb = (sb * 4 + vis / 2) / vis;
                }
                us[c] = ((UR * sr + UG * sg + UB * sb + off) >> 18).clamp(0, 255) as u8;
                vs[c] = ((VR * sr + VG * sg + VB * sb + off) >> 18).clamp(0, 255) as u8;
            }
        }
    }

    // Smoothly fill hidden luma (16x16 blocks) and chroma (8x8 blocks) just like webp-lossy's
    // hide_transparent so transparent interiors cost minimal VP8 bits and don't ring at edges.
    fill_hidden_blocks(&mut y_plane, w, h, 16, |x, y| {
        data[(y * w + x) * 4 + 3] == 0
    });
    fill_hidden_blocks(&mut u_plane, cw, ch, 8, |x, y| hidden_chroma[y * cw + x]);
    fill_hidden_blocks(&mut v_plane, cw, ch, 8, |x, y| hidden_chroma[y * cw + x]);

    PreparedYuv {
        y: y_plane,
        u: u_plane,
        v: v_plane,
    }
}

fn fill_hidden_blocks(
    plane: &mut [u8],
    w: usize,
    h: usize,
    block: usize,
    is_hidden: impl Fn(usize, usize) -> bool,
) {
    for by in (0..h).step_by(block) {
        for bx in (0..w).step_by(block) {
            let x1 = (bx + block).min(w);
            let y1 = (by + block).min(h);
            let mut sum = 0u32;
            let mut count = 0u32;
            let mut any_hidden = false;
            for y in by..y1 {
                let row = y * w;
                for x in bx..x1 {
                    if is_hidden(x, y) {
                        any_hidden = true;
                    } else {
                        sum += u32::from(plane[row + x]);
                        count += 1;
                    }
                }
            }
            if !any_hidden {
                continue;
            }
            if let Some(mean) = (sum + count / 2).checked_div(count) {
                let mean = mean as u8;
                for y in by..y1 {
                    let row = y * w;
                    for x in bx..x1 {
                        if is_hidden(x, y) {
                            plane[row + x] = mean;
                        }
                    }
                }
            } else {
                for y in by..y1 {
                    let row = y * w;
                    for x in bx..x1 {
                        plane[row + x] = if by > 0 {
                            plane[(by - 1) * w + x]
                        } else if bx > 0 {
                            plane[row + bx - 1]
                        } else {
                            128
                        };
                    }
                }
            }
        }
    }
}

enum LossyOutcome {
    Selected(Encoding),
    QualityFailed,
    TooLarge(Encoding),
}

fn adaptive_retry_quality(
    preset: Quality,
    initial_quality: u8,
    output_bytes: usize,
    source_bytes: u64,
) -> u8 {
    let (min_q, max_q) = match preset {
        Quality::Balanced => (62u8, initial_quality.saturating_sub(3)),
        Quality::Smaller => (46u8, initial_quality.saturating_sub(3)),
    };
    if output_bytes == 0 || source_bytes == 0 {
        return initial_quality.saturating_sub(6).clamp(min_q, max_q);
    }
    let ratio = (source_bytes as f64 * 0.95) / (output_bytes as f64);
    if ratio >= 1.0 {
        return max_q;
    }
    let drop = (-ratio.ln() / 0.032).round().clamp(3.0, 20.0) as u8;
    initial_quality.saturating_sub(drop).clamp(min_q, max_q)
}

fn try_lossy(
    source: PixelView<'_>,
    profile: Option<&[u8]>,
    options: CompressOptions,
) -> Result<LossyOutcome, String> {
    if source.width == 0 || source.height == 0 {
        return Ok(LossyOutcome::QualityFailed);
    }
    let limits = options.preset.limits();
    let quality_steps = limits.steps;
    let yuv = prepare_yuv420(source);
    let alph_payload = if source.has_transparency {
        Some(alpha::encode_alpha_chunk(
            source.raw,
            source.width,
            source.height,
        )?)
    } else {
        None
    };

    let smaller_than_source = |len: usize| {
        options
            .source_bytes
            .is_none_or(|size| (len as u64) < size)
    };
    let fits = |len: usize| !options.must_shrink || smaller_than_source(len);

    let mut size_retry = [quality_steps[0].saturating_sub(6)];
    let mut qualities = quality_steps.as_slice();
    let mut passing_oversized: Option<Encoding> = None;
    let mut fallback_lossy: Option<Encoding> = None;
    let mut smallest_lossy: Option<Encoding> = None;
    let mut rejected_for_size = false;

    let finalize_candidate =
        |vp8_webp: Vec<u8>, quality: u8| -> Result<Encoding, String> {
            let data = if let Some(alph) = alph_payload.as_deref() {
                mux_vp8_with_alpha(
                    &vp8_webp,
                    source.width,
                    source.height,
                    alph,
                    profile,
                )?
            } else {
                vp8_webp
            };
            Ok(Encoding {
                data,
                mode: Mode::Lossy(quality),
            })
        };

    let record_lossy = |candidate: Encoding,
                        fallback_lossy: &mut Option<Encoding>,
                        smallest_lossy: &mut Option<Encoding>| {
        if smaller_than_source(candidate.data.len()) {
            *fallback_lossy = Some(candidate);
        } else if smallest_lossy
            .as_ref()
            .is_none_or(|best| candidate.data.len() < best.data.len())
        {
            *smallest_lossy = Some(candidate);
        }
    };

    while let Some((&quality, remaining)) = qualities.split_first() {
        qualities = remaining;

        let mut config = Config::new(f32::from(quality)).with_method(options.preset.method());
        config.sns_strength = options.preset.sns_strength();
        let mut encoder = Encoder::new(config);
        // When alpha is absent, let webp-lossy embed ICCP directly to avoid re-muxing.
        if alph_payload.is_none()
            && let Some(profile) = profile
        {
            encoder.set_icc_profile(profile.to_vec());
        }

        let output = encoder
            .encode(Picture::Yuv420 {
                width: source.width,
                height: source.height,
                y: &yuv.y,
                u: &yuv.u,
                v: &yuv.v,
            })
            .map_err(|error| format!("WebP 编码失败：{error}"))?;

        let final_len = if let Some(alph) = alph_payload.as_deref() {
            let vp8_len = find_riff_chunk(&output.data, b"VP8 ")
                .ok_or_else(|| "WebP 编码输出缺少 VP8 数据块".to_string())?
                .len();
            muxed_webp_len(vp8_len, alph.len(), profile.map(<[u8]>::len))
        } else {
            output.data.len()
        };

        if fits(final_len) {
            let quality_ok =
                check_quality_from_recon(source, &output.reconstruction, limits);
            if quality_ok {
                let candidate = finalize_candidate(output.data, quality)?;
                if smaller_than_source(candidate.data.len()) {
                    return Ok(LossyOutcome::Selected(candidate));
                }
                if quality == quality_steps[0]
                    && let Some(source_bytes) = options.source_bytes
                {
                    size_retry[0] = adaptive_retry_quality(
                        options.preset,
                        quality,
                        candidate.data.len(),
                        source_bytes,
                    );
                    passing_oversized = Some(candidate);
                    qualities = &size_retry;
                    continue;
                }
                return Ok(LossyOutcome::Selected(candidate));
            }
            if options.source_is_lossy && !options.must_shrink {
                let candidate = finalize_candidate(output.data, quality)?;
                let already_oversized = !smaller_than_source(candidate.data.len());
                record_lossy(candidate, &mut fallback_lossy, &mut smallest_lossy);
                // When an already-lossy source (e.g. heavily compressed noisy JPEG) already
                // exceeds source_bytes at q0, escalating quality to 84/95 can only bloat further.
                if quality == quality_steps[0] && already_oversized {
                    break;
                }
            }
            continue;
        }

        rejected_for_size = true;
        let is_new_smallest = smallest_lossy
            .as_ref()
            .is_none_or(|best| final_len < best.data.len());
        if is_new_smallest {
            smallest_lossy = Some(finalize_candidate(output.data, quality)?);
        }
        if quality == quality_steps[0]
            && let Some(source_bytes) = options.source_bytes
        {
            // Estimate one smaller quality attempt, still gated by the same perceptual checks.
            size_retry[0] =
                adaptive_retry_quality(options.preset, quality, final_len, source_bytes);
            qualities = &size_retry;
            continue;
        }
        break;
    }

    if let Some(candidate) = passing_oversized {
        return Ok(LossyOutcome::Selected(candidate));
    }
    if options.source_is_lossy
        && !options.must_shrink
        && let Some(candidate) = fallback_lossy.or_else(|| smallest_lossy.take())
    {
        return Ok(LossyOutcome::Selected(candidate));
    }
    if rejected_for_size
        && let Some(smallest) = smallest_lossy
    {
        return Ok(LossyOutcome::TooLarge(smallest));
    }
    Ok(LossyOutcome::QualityFailed)
}

fn muxed_webp_len(vp8_len: usize, alph_len: usize, icc_len: Option<usize>) -> usize {
    let icc_chunk = icc_len.map_or(0, |n| 8 + n + (n & 1));
    12 + 18 + icc_chunk + 8 + alph_len + (alph_len & 1) + 8 + vp8_len + (vp8_len & 1)
}

fn mux_vp8_with_alpha(
    vp8_webp: &[u8],
    width: u32,
    height: u32,
    alph: &[u8],
    profile: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let vp8 = find_riff_chunk(vp8_webp, b"VP8 ")
        .ok_or_else(|| "WebP 编码输出缺少 VP8 数据块".to_string())?;
    let total_len = muxed_webp_len(vp8.len(), alph.len(), profile.map(<[u8]>::len));
    let riff_len = u32::try_from(total_len.saturating_sub(8))
        .map_err(|_| "WebP 输出体积超出 RIFF 限制".to_string())?;

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WEBP");

    // VP8X extended header: bit 5 = ICCP (0x20), bit 4 = Alpha (0x10).
    let flags = 0x10u8 | if profile.is_some() { 0x20 } else { 0 };
    let w_minus_1 = (width - 1).to_le_bytes();
    let h_minus_1 = (height - 1).to_le_bytes();
    out.extend_from_slice(b"VP8X");
    out.extend_from_slice(&10u32.to_le_bytes());
    out.extend_from_slice(&[flags, 0, 0, 0]);
    out.extend_from_slice(&w_minus_1[..3]);
    out.extend_from_slice(&h_minus_1[..3]);

    if let Some(icc) = profile {
        append_chunk(&mut out, b"ICCP", icc)?;
    }
    append_chunk(&mut out, b"ALPH", alph)?;
    append_chunk(&mut out, b"VP8 ", vp8)?;
    Ok(out)
}

fn append_chunk(out: &mut Vec<u8>, fourcc: &[u8; 4], payload: &[u8]) -> Result<(), String> {
    let len = u32::try_from(payload.len()).map_err(|_| "WebP 数据块超出大小限制".to_string())?;
    out.extend_from_slice(fourcc);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        out.push(0);
    }
    Ok(())
}

fn find_riff_chunk<'a>(webp: &'a [u8], fourcc: &[u8; 4]) -> Option<&'a [u8]> {
    if webp.get(..4)? != b"RIFF" || webp.get(8..12)? != b"WEBP" {
        return None;
    }
    let mut offset = 12;
    while let Some(header) = webp.get(offset..offset + 8) {
        let length = u32::from_le_bytes(header[4..].try_into().ok()?) as usize;
        let start = offset + 8;
        let end = start.checked_add(length)?;
        if end > webp.len() {
            return None;
        }
        if &header[..4] == fourcc {
            return Some(&webp[start..end]);
        }
        offset = end.checked_add(length % 2)?;
    }
    None
}

/// Exact fast scan checking whether the full image has at most 16 distinct ARGB colors
/// (eligible for 1/2/4-bit packed VP8L palettes). Exits immediately on color #17 (<0.01 ms
/// on photos and antialiased screenshots; <0.4 ms on 1 MP flat graphics).
fn has_at_most_16_colors(view: PixelView<'_>) -> bool {
    let mut palette = [0u32; 16];
    let mut len = 0usize;
    let mut last = u32::MAX;

    if view.channels == 4 {
        for &[r, g, b, a] in view.raw.as_chunks::<4>().0 {
            let key = u32::from_le_bytes([r, g, b, a]);
            if len > 0 && key == last {
                continue;
            }
            last = key;
            if !palette[..len].contains(&key) {
                if len == 16 {
                    return false;
                }
                palette[len] = key;
                len += 1;
            }
        }
    } else {
        for &[r, g, b] in view.raw.as_chunks::<3>().0 {
            let key = u32::from_le_bytes([r, g, b, 255]);
            if len > 0 && key == last {
                continue;
            }
            last = key;
            if !palette[..len].contains(&key) {
                if len == 16 {
                    return false;
                }
                palette[len] = key;
                len += 1;
            }
        }
    }
    true
}

fn encode_lossless(
    view: PixelView<'_>,
    profile: Option<&[u8]>,
    mode: Mode,
    preset: Quality,
) -> Result<Encoding, String> {
    let (width, height) = view.dimensions();
    let pixel_count = u64::from(width).saturating_mul(u64::from(height));
    if pixel_count >= MIN_OPTIMIZED_LOSSLESS_PIXELS
        && let Some(data) = encode_optimized_lossless(
            view,
            profile,
            preset.lossless_z_level(width, height, has_at_most_16_colors(view)),
        )
    {
        return Ok(Encoding { data, mode });
    }

    let color = view.color_type();
    let raw_for_fallback: Cow<'_, [u8]> = if color == ColorType::Rgb8 && view.channels == 4 {
        let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
        for &[r, g, b, _] in view.raw.as_chunks::<4>().0 {
            rgb.extend_from_slice(&[r, g, b]);
        }
        Cow::Owned(rgb)
    } else {
        Cow::Borrowed(view.raw)
    };

    let mut data = Vec::new();
    let mut encoder = WebPEncoder::new(&mut data);
    if let Some(profile) = profile {
        encoder.set_icc_profile(profile.to_vec());
    }
    encoder
        .encode(&raw_for_fallback, width, height, color)
        .map_err(|error| format!("WebP 编码失败：{error}"))?;
    Ok(Encoding { data, mode })
}

fn encode_optimized_lossless(
    view: PixelView<'_>,
    profile: Option<&[u8]>,
    z_level: u8,
) -> Option<Vec<u8>> {
    let (width, height) = view.dimensions();
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return None;
    }
    // Opaque RGBA8 inputs (e.g. macOS PNG screenshots) go straight into webp-rust with zero copy.
    let rgba: Cow<'_, [u8]> = if view.channels == 4 {
        Cow::Borrowed(view.raw)
    } else {
        let chunks = view.raw.as_chunks::<3>().0;
        let mut buffer = Vec::with_capacity(chunks.len().saturating_mul(4));
        for &[r, g, b] in chunks {
            buffer.extend_from_slice(&[r, g, b, 255]);
        }
        Cow::Owned(buffer)
    };
    let mut data = encode_lossless_rgba_to_webp_with_config(
        width as usize,
        height as usize,
        &rgba,
        &LosslessEncodingConfig { z_level },
    )
    .ok()?;
    if let Some(profile) = profile {
        data = wrap_vp8l_with_icc(&data, width, height, profile)?;
    }
    let mut decoder = WebPDecoder::new(Cursor::new(&data)).ok()?;
    if decoder.dimensions() != (width, height) {
        return None;
    }
    if decoder.icc_profile().ok().flatten().as_deref() != profile {
        return None;
    }
    let decoded_has_alpha = decoder.has_alpha();
    if decoded_has_alpha {
        let mut decoded = vec![0; rgba.len()];
        decoder.read_image(&mut decoded).ok()?;
        (decoded == rgba.as_ref()).then_some(data)
    } else if !view.has_transparency {
        let pixel_count = (width as usize).checked_mul(height as usize)?;
        let mut decoded = vec![0; pixel_count.checked_mul(3)?];
        decoder.read_image(&mut decoded).ok()?;
        let matches = if view.channels == 3 {
            decoded == view.raw
        } else {
            view.raw
                .as_chunks::<4>()
                .0
                .iter()
                .zip(decoded.as_chunks::<3>().0.iter())
                .all(|(src, dec)| src[0] == dec[0] && src[1] == dec[1] && src[2] == dec[2])
        };
        matches.then_some(data)
    } else {
        None
    }
}

fn wrap_vp8l_with_icc(webp: &[u8], width: u32, height: u32, profile: &[u8]) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || width > (1 << 24) || height > (1 << 24) {
        return None;
    }
    let payload = find_riff_chunk(webp, b"VP8L")?;
    if payload.first().copied() != Some(0x2f) {
        return None;
    }
    let header_word = u32::from_le_bytes(payload.get(1..5)?.try_into().ok()?);
    let has_alpha = ((header_word >> 28) & 1) != 0;

    let iccp_pad = profile.len() % 2;
    let vp8l_pad = payload.len() % 2;
    let total_len = 12 + 18 + 8 + profile.len() + iccp_pad + 8 + payload.len() + vp8l_pad;
    let riff_len = u32::try_from(total_len.checked_sub(8)?).ok()?;
    let iccp_len = u32::try_from(profile.len()).ok()?;
    let vp8l_len = u32::try_from(payload.len()).ok()?;

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WEBP");

    // VP8X extended header: bit 5 = ICCP (0x20), bit 4 = Alpha (0x10).
    let flags = 0x20u8 | if has_alpha { 0x10 } else { 0 };
    let w_minus_1 = (width - 1).to_le_bytes();
    let h_minus_1 = (height - 1).to_le_bytes();
    out.extend_from_slice(b"VP8X");
    out.extend_from_slice(&10u32.to_le_bytes());
    out.extend_from_slice(&[flags, 0, 0, 0]);
    out.extend_from_slice(&w_minus_1[..3]);
    out.extend_from_slice(&h_minus_1[..3]);

    out.extend_from_slice(b"ICCP");
    out.extend_from_slice(&iccp_len.to_le_bytes());
    out.extend_from_slice(profile);
    if iccp_pad == 1 {
        out.push(0);
    }

    out.extend_from_slice(b"VP8L");
    out.extend_from_slice(&vp8l_len.to_le_bytes());
    out.extend_from_slice(payload);
    if vp8l_pad == 1 {
        out.push(0);
    }
    Some(out)
}

fn sample_coordinates((width, height): (u32, u32)) -> impl Iterator<Item = (u32, u32)> {
    let valid = width > 0 && height > 0;
    let w_last = width.saturating_sub(1);
    let h_last = height.saturating_sub(1);
    // Odd stride avoids phase-locking with 8x8/16x16 macroblock grids and common 44/48px UI rows.
    let step_x = ((width / 80).max(1) | 1) as usize;
    let step_y = ((height / 80).max(1) | 1) as usize;
    // Include the last row and column to check partially filled codec blocks.
    let columns = (0..w_last).step_by(step_x).chain(valid.then_some(w_last));
    (0..h_last)
        .step_by(step_y)
        .chain(valid.then_some(h_last))
        .flat_map(move |y| columns.clone().map(move |x| (x, y)))
}

#[inline(always)]
fn color_difference(a: &[u8; 3], b: &[u8; 3]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

#[inline(always)]
fn neighborhood_step(view: PixelView<'_>, x: u32, y: u32) -> u8 {
    let p = view.pixel_rgba(x, y);
    let rgb = [p[0], p[1], p[2]];
    let right = view.pixel_rgba((x + 1).min(view.width - 1), y);
    let below = view.pixel_rgba(x, (y + 1).min(view.height - 1));
    let mut step = 0u8;
    if right[3] != 0 {
        step = step.max(color_difference(&rgb, &[right[0], right[1], right[2]]));
    }
    if below[3] != 0 {
        step = step.max(color_difference(&rgb, &[below[0], below[1], below[2]]));
    }
    step
}

#[inline(always)]
fn is_dark(pixel: &[u8; 3]) -> bool {
    pixel[0] < 80 && pixel[1] < 80 && pixel[2] < 80
}

#[derive(Debug, PartialEq, Eq)]
enum SmoothDecision {
    Protected(Mode),
    PreferLossless(Mode),
}

struct SmoothAnalysis {
    decision: Option<SmoothDecision>,
}

fn analyze_smoothness(view: PixelView<'_>) -> SmoothAnalysis {
    let mut samples = 0usize;
    let mut smooth = 0usize;
    let mut exact_flat = 0usize;
    let mut smooth_in_shadows = 0usize;
    let mut gradual_changes = 0usize;
    let mut unique_colors = HashSet::<u32>::with_capacity(64);
    let mut colors_capped = false;

    for (x, y) in sample_coordinates(view.dimensions()) {
        let p = view.pixel_rgba(x, y);
        if view.has_transparency && p[3] == 0 {
            continue;
        }
        let rgb = [p[0], p[1], p[2]];
        if !colors_capped {
            let key = (u32::from(p[0]) << 16) | (u32::from(p[1]) << 8) | u32::from(p[2]);
            unique_colors.insert(key);
            if unique_colors.len() > 256 {
                colors_capped = true;
            }
        }
        samples += 1;
        let step = neighborhood_step(view, x, y);
        if step == 0 {
            exact_flat += 1;
        }
        if step <= 3 {
            smooth += 1;
            smooth_in_shadows += usize::from(is_dark(&rgb));
            gradual_changes += usize::from(step > 0);
        }
    }

    let low_color = !colors_capped && unique_colors.len() <= 256;
    if samples == 0 {
        return SmoothAnalysis { decision: None };
    }

    let mode = if gradual_changes * 20 >= samples {
        Mode::NearLossless
    } else {
        Mode::Lossless
    };

    // VP8 quantization and chroma subsampling are especially visible in dark gradients.
    if smooth * 4 >= samples * 3 && smooth_in_shadows * 2 >= samples {
        return SmoothAnalysis {
            decision: Some(SmoothDecision::Protected(mode)),
        };
    }

    // Transparent flat UI/icon assets (high exact-flat ratio) benefit from palette VP8L,
    // whereas smooth continuous transparent banners (low exact-flat, high color count)
    // compress dramatically smaller as lossy VP8 + VP8L alpha.
    if view.has_transparency {
        if exact_flat * 100 >= samples * 65 || (low_color && smooth * 100 >= samples * 90) {
            return SmoothAnalysis {
                decision: Some(SmoothDecision::PreferLossless(Mode::Lossless)),
            };
        }
        return SmoothAnalysis { decision: None };
    }

    // Screen/UI screenshots and flat artwork have large exact-flat areas (step == 0).
    // Guard smooth-only bright gradients against large high-color continuous photos.
    let is_flat_ui = exact_flat * 100 >= samples * 65;
    let is_smooth_graphic =
        smooth * 100 >= samples * 95 && (exact_flat * 100 >= samples * 20 || low_color);
    if is_flat_ui || is_smooth_graphic {
        return SmoothAnalysis {
            decision: Some(SmoothDecision::PreferLossless(mode)),
        };
    }

    SmoothAnalysis { decision: None }
}

#[cfg(test)]
fn smooth_image_mode(image: &RgbImage) -> Option<SmoothDecision> {
    analyze_smoothness(PixelView::from_rgb(image)).decision
}

// Exact libwebp / image-webp Rec. 601 fancy bilinear YUV420 -> RGB point conversion.
#[inline(always)]
fn mulhi(v: u8, coeff: u16) -> i32 {
    ((u32::from(v) * u32::from(coeff)) >> 8) as i32
}

#[inline(always)]
fn yuv_clip(v: i32) -> u8 {
    (v >> 6).clamp(0, 255) as u8
}

#[inline(always)]
fn fancy_chroma(main: u8, s1: u8, s2: u8, t: u8) -> u8 {
    ((9 * u16::from(main) + 3 * u16::from(s1) + 3 * u16::from(s2) + u16::from(t) + 8) >> 4) as u8
}

#[inline(always)]
fn fancy_chroma_pair(coord: usize, dim: usize, chroma_dim: usize) -> (usize, usize) {
    if coord == 0 {
        (0, 0)
    } else if coord + 1 == dim && dim.is_multiple_of(2) {
        (chroma_dim - 1, chroma_dim - 1)
    } else if !coord.is_multiple_of(2) {
        (coord / 2, (coord / 2 + 1).min(chroma_dim - 1))
    } else {
        (coord / 2, coord / 2 - 1)
    }
}

#[inline(always)]
fn yuv420_fancy_rgb(recon: &Yuv420Buf, x: u32, y: u32) -> [u8; 3] {
    let w = recon.width as usize;
    let h = recon.height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    let xu = x as usize;
    let yu = y as usize;

    let y_val = recon.y[yu * w + xu];
    let (cx0, cx1) = fancy_chroma_pair(xu, w, cw);
    let (cy0, cy1) = fancy_chroma_pair(yu, h, ch);
    let r0 = cy0 * cw;
    let r1 = cy1 * cw;

    let u_val = fancy_chroma(
        recon.u[r0 + cx0],
        recon.u[r0 + cx1],
        recon.u[r1 + cx0],
        recon.u[r1 + cx1],
    );
    let v_val = fancy_chroma(
        recon.v[r0 + cx0],
        recon.v[r0 + cx1],
        recon.v[r1 + cx0],
        recon.v[r1 + cx1],
    );

    let y_term = mulhi(y_val, 19077);
    let r = yuv_clip(y_term + mulhi(v_val, 26149) - 14234);
    let g = yuv_clip(y_term - mulhi(u_val, 6419) - mulhi(v_val, 13320) + 8708);
    let b = yuv_clip(y_term + mulhi(u_val, 33050) - 17685);
    [r, g, b]
}

fn check_quality_from_recon(
    source: PixelView<'_>,
    recon: &Yuv420Buf,
    limits: QualityLimits,
) -> bool {
    if source.width == 0
        || source.height == 0
        || recon.width != source.width
        || recon.height != source.height
    {
        return false;
    }
    check_sampled_pixels(source, limits, |x, y| yuv420_fancy_rgb(recon, x, y))
}

fn check_sampled_pixels(
    source: PixelView<'_>,
    limits: QualityLimits,
    sample_output_rgb: impl Fn(u32, u32) -> [u8; 3],
) -> bool {
    let mut samples = 0u32;
    let mut error_sum = 0u32;
    let mut local_errors = 0u32;
    let mut dark_errors = 0u32;
    let mut border_samples = 0u32;
    let mut border_errors = 0u32;
    let right = source.width - 1;
    let bottom = source.height - 1;

    for (x, y) in sample_coordinates(source.dimensions()) {
        let original = source.pixel_rgba(x, y);
        let original_rgb = [original[0], original[1], original[2]];
        let alpha = original[3];
        let output = sample_output_rgb(x, y);

        // Alpha is preserved losslessly, so the color error after compositing is scaled
        // by opacity regardless of the background behind the image.
        let error =
            (u16::from(color_difference(&original_rgb, &output)) * u16::from(alpha) + 127) / 255;
        samples += 1;
        error_sum += u32::from(error);
        local_errors += u32::from(error > u16::from(limits.local_limit));
        if x == right || y == bottom {
            border_samples += 1;
            border_errors += u32::from(error > 32);
        }

        if alpha == 255 && is_dark(&original_rgb) && neighborhood_step(source, x, y) <= 3 {
            // Compare signed steps at native resolution so introduced band edges
            // and color shifts in shadows contribute even when mean error is low.
            let neighbors = [
                ((x + 1).min(right), y),
                (x, (y + 1).min(bottom)),
            ];
            let discontinuity = neighbors.into_iter().any(|(nx, ny)| {
                let original_neighbor = source.pixel_rgba(nx, ny);
                if original_neighbor[3] != 255 {
                    return false;
                }
                let output_neighbor = sample_output_rgb(nx, ny);
                (0..3).any(|channel| {
                    let original_step =
                        i16::from(original_neighbor[channel]) - i16::from(original_rgb[channel]);
                    let output_step =
                        i16::from(output_neighbor[channel]) - i16::from(output[channel]);
                    (original_step - output_step).abs() > limits.dark_step_limit
                })
            });
            dark_errors += u32::from(error > limits.dark_error_limit || discontinuity);
        }
    }

    error_sum as f32 <= limits.mean_limit * samples as f32
        && local_errors * 20 <= samples
        && dark_errors <= (samples / 100).max(4)
        && border_errors * 12 <= border_samples
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, Rgba, RgbaImage};

    fn test_options(preset: Quality) -> CompressOptions {
        CompressOptions {
            preset,
            source_bytes: None,
            must_shrink: false,
            source_is_lossy: false,
        }
    }

    #[test]
    fn yuv420_fancy_point_sampler_matches_image_webp_decoder_bit_for_bit() {
        for (w, h) in [(1, 1), (17, 15), (32, 24), (33, 24), (32, 25), (65, 51)] {
            let source = RgbImage::from_fn(w, h, |x, y| {
                Rgb([
                    ((x * 13 + y * 7) % 256) as u8,
                    ((x * 5 + y * 19 + 40) % 256) as u8,
                    ((x * 23 + y * 3 + 90) % 256) as u8,
                ])
            });
            let output = Encoder::new(Config::new(72.0).with_method(2))
                .encode(Picture::Rgb {
                    width: w,
                    height: h,
                    data: source.as_raw(),
                })
                .unwrap();

            let mut decoder = WebPDecoder::new(Cursor::new(&output.data)).unwrap();
            let mut decoded = vec![0u8; (w as usize) * (h as usize) * 3];
            decoder.read_image(&mut decoded).unwrap();

            for y in 0..h {
                for x in 0..w {
                    let idx = (y as usize * w as usize + x as usize) * 3;
                    let expected = [decoded[idx], decoded[idx + 1], decoded[idx + 2]];
                    let actual = yuv420_fancy_rgb(&output.reconstruction, x, y);
                    assert_eq!(actual, expected, "mismatch at ({x}, {y}) for {w}x{h}");
                }
            }
        }
    }

    #[test]
    fn palette_compression_preserves_every_pixel_of_a_mask() {
        let source = RgbaImage::from_fn(600, 450, |x, y| {
            let alpha = if (x / 10 + y / 10).is_multiple_of(2) {
                255
            } else {
                0
            };
            Rgba([55, 90, 130, alpha])
        });
        let mut baseline = Vec::new();
        WebPEncoder::new(&mut baseline)
            .encode(
                source.as_raw(),
                source.width(),
                source.height(),
                ColorType::Rgba8,
            )
            .unwrap();
        let output =
            compress(source.clone().into(), None, test_options(Quality::Balanced)).unwrap();

        assert_eq!(output.mode, Mode::Lossless);
        assert!(output.data.len() < baseline.len());
        assert_eq!(
            image::load_from_memory(&output.data).unwrap().into_rgba8(),
            source
        );
    }

    #[test]
    fn protects_dark_gradients_at_every_preset() {
        let source = RgbImage::from_fn(670, 494, |x, y| {
            Rgb([(x / 12) as u8 + 8, (y / 11) as u8 + 6, ((x + y) / 30) as u8])
        });
        for (preset, _, _) in Quality::OPTIONS {
            let encoding = compress(source.clone().into(), None, test_options(preset)).unwrap();
            let decoded = image::load_from_memory(&encoding.data).unwrap().into_rgb8();
            assert_eq!(encoding.mode, Mode::NearLossless);
            assert!(
                source
                    .pixels()
                    .zip(decoded.pixels())
                    .all(|(a, b)| color_difference(&a.0, &b.0) <= 1)
            );
        }
    }

    #[test]
    fn preserves_color_and_alpha_on_transparent_edges() {
        let source = RgbaImage::from_fn(49, 31, |x, y| Rgba([55, 90, 130, (x + y) as u8]));
        let encoding =
            compress(source.clone().into(), None, test_options(Quality::Balanced)).unwrap();
        assert_eq!(encoding.mode, Mode::Lossless);
        let decoded = image::load_from_memory(&encoding.data).unwrap();
        assert_eq!(decoded.into_rgba8(), source);
    }

    #[test]
    fn rejects_hard_steps_and_discolored_borders() {
        let source = RgbImage::from_fn(127, 103, |x, y| {
            Rgb([(x / 5) as u8 + 5, (y / 5) as u8 + 7, 12])
        });
        let banded = RgbImage::from_fn(127, 103, |x, y| {
            if x == 126 || y == 102 {
                Rgb([0, 45, 0])
            } else {
                let original = source.get_pixel(x, y);
                Rgb(original.0.map(|value| value / 10 * 10))
            }
        });
        assert!(!check_sampled_pixels(
            PixelView::from_rgb(&source),
            Quality::Balanced.limits(),
            |x, y| banded.get_pixel(x, y).0,
        ));
    }

    #[test]
    fn palette_compression_preserves_icc_profile_and_pixels() {
        let source = RgbaImage::from_fn(600, 450, |x, y| {
            let alpha = if (x / 10 + y / 10).is_multiple_of(2) {
                255
            } else {
                0
            };
            Rgba([55, 90, 130, alpha])
        });
        // Odd-length synthetic RGB ICC profile to exercise RIFF 2-byte padding too.
        let mut profile = vec![0u8; 37];
        profile[16..20].copy_from_slice(b"RGB ");
        profile[36] = 0x5a;

        let mut baseline = Vec::new();
        let mut encoder = WebPEncoder::new(&mut baseline);
        encoder.set_icc_profile(profile.clone());
        encoder
            .encode(
                source.as_raw(),
                source.width(),
                source.height(),
                ColorType::Rgba8,
            )
            .unwrap();

        let output = compress(
            source.clone().into(),
            Some(&profile),
            test_options(Quality::Balanced),
        )
        .unwrap();

        assert_eq!(output.mode, Mode::Lossless);
        assert!(output.data.len() < baseline.len());
        let mut decoder = WebPDecoder::new(Cursor::new(&output.data)).unwrap();
        assert_eq!(
            decoder.icc_profile().unwrap().as_deref(),
            Some(profile.as_slice())
        );
        let mut decoded = vec![0; source.as_raw().len()];
        decoder.read_image(&mut decoded).unwrap();
        assert_eq!(decoded, source.as_raw().as_slice());
    }

    #[test]
    fn prepare_yuv420_ignores_dirty_and_diagonal_transparent_pixels_in_chroma_blocks() {
        // 2x2 block has 1 visible red pixel at (0,0) and 3 dirty green transparent pixels
        // including the diagonal corner (1,1).
        let mut source = RgbaImage::from_pixel(4, 4, Rgba([0, 255, 0, 0]));
        source.put_pixel(0, 0, Rgba([220, 40, 40, 255]));
        let yuv = prepare_yuv420(PixelView::from_rgba(&source, true));

        // Expected chroma for pure [220, 40, 40] (no green contamination!).
        let pure_red = RgbImage::from_pixel(2, 2, Rgb([220, 40, 40]));
        let expected = prepare_yuv420(PixelView::from_rgb(&pure_red));
        assert_eq!(yuv.u[0], expected.u[0]);
        assert_eq!(yuv.v[0], expected.v[0]);
    }

    #[test]
    fn multi_color_transparent_flat_icon_prefers_lossless() {
        let source = RgbaImage::from_fn(256, 256, |x, y| {
            let dx = x as i32 - 128;
            let dy = y as i32 - 128;
            if dx * dx + dy * dy > 100 * 100 {
                Rgba([0, 0, 0, 0])
            } else if dx.abs() < 24 || dy.abs() < 24 {
                Rgba([255, 255, 255, 255])
            } else {
                Rgba([88, 66, 189, 255])
            }
        });
        let output = compress(
            DynamicImage::ImageRgba8(source.clone()),
            None,
            CompressOptions {
                preset: Quality::Balanced,
                source_bytes: Some(20_000),
                must_shrink: false,
                source_is_lossy: false,
            },
        )
        .unwrap();
        assert_eq!(output.mode, Mode::Lossless);
        assert_eq!(
            image::load_from_memory(&output.data).unwrap().into_rgba8(),
            source
        );
    }

    #[test]
    fn sample_coordinates_handles_zero_dimensions() {
        assert_eq!(sample_coordinates((0, 10)).count(), 0);
        assert_eq!(sample_coordinates((10, 0)).count(), 0);
        assert_eq!(sample_coordinates((0, 0)).count(), 0);
        assert_eq!(smooth_image_mode(&RgbImage::new(0, 10)), None);
        assert_eq!(smooth_image_mode(&RgbImage::new(10, 0)), None);
    }

    #[test]
    fn dark_border_against_transparent_neighbor_does_not_false_positive() {
        let source = RgbaImage::from_fn(32, 32, |x, _| {
            if x < 16 {
                Rgba([20, 20, 20, 255])
            } else {
                // Dirty RGB in fully transparent area should not trigger dark discontinuity.
                Rgba([250, 10, 240, 0])
            }
        });
        let yuv = prepare_yuv420(PixelView::from_rgba(&source, true));
        let output = Encoder::new(Config::new(75.0).with_method(2))
            .encode(Picture::Yuv420 {
                width: 32,
                height: 32,
                y: &yuv.y,
                u: &yuv.u,
                v: &yuv.v,
            })
            .unwrap();
        assert!(check_quality_from_recon(
            PixelView::from_rgba(&source, true),
            &output.reconstruction,
            Quality::Balanced.limits(),
        ));
    }

    #[test]
    fn white_background_jpeg_screenshot_does_not_bloat_to_lossless() {
        // Simulate a clean white-background document/UI screenshot saved as JPEG (~96%+ smooth).
        let canvas = RgbImage::from_fn(600, 600, |x, y| {
            if ((100..=101).contains(&y) || (260..=261).contains(&y))
                && (40..=320).contains(&x)
                && (x / 7) % 3 != 0
            {
                Rgb([45, 50, 60])
            } else if ((x == 350 || x == 550) && (120..=160).contains(&y))
                || ((y == 120 || y == 160) && (350..=550).contains(&x))
            {
                Rgb([210, 40, 40])
            } else {
                Rgb([255, 255, 255])
            }
        });
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 75)
            .encode_image(&DynamicImage::ImageRgb8(canvas))
            .unwrap();
        let decoded_jpeg = image::load_from_memory(&jpeg).unwrap();
        let rgb = decoded_jpeg.to_rgb8();
        assert!(matches!(
            smooth_image_mode(&rgb),
            Some(SmoothDecision::PreferLossless(_))
        ));

        let mut baseline_lossless = Vec::new();
        WebPEncoder::new(&mut baseline_lossless)
            .encode(rgb.as_raw(), rgb.width(), rgb.height(), ColorType::Rgb8)
            .unwrap();
        let output = compress(
            decoded_jpeg,
            None,
            CompressOptions {
                preset: Quality::Balanced,
                source_bytes: Some(jpeg.len() as u64),
                must_shrink: false,
                source_is_lossy: true,
            },
        )
        .unwrap();

        assert!(matches!(output.mode, Mode::Lossy(_)));
        assert!(output.data.len() < baseline_lossless.len());
        assert!((output.data.len() as u64) < jpeg.len() as u64);
    }

    #[test]
    fn optimized_lossless_shrinks_high_color_ui_screenshot_below_png() {
        // Synthetic antialiased UI table screenshot with >256 distinct RGB colors.
        let source = RgbImage::from_fn(480, 480, |x, y| {
            if (y % 48) < 2 {
                Rgb([232, 235, 240])
            } else if (x / 12 + y / 48) % 5 == 0 && (y % 48) >= 14 && (y % 48) <= 26 {
                let shade = ((x * 13 + y * 7) % 180) as u8;
                Rgb([shade, shade.saturating_add(12), shade.saturating_add(24)])
            } else {
                Rgb([255, 255, 255])
            }
        });
        let mut baseline = Vec::new();
        WebPEncoder::new(&mut baseline)
            .encode(
                source.as_raw(),
                source.width(),
                source.height(),
                ColorType::Rgb8,
            )
            .unwrap();
        let optimized = encode_lossless(
            PixelView::from_rgb(&source),
            None,
            Mode::Lossless,
            Quality::Balanced,
        )
        .unwrap();

        assert!(optimized.data.len() < baseline.len());
        assert_eq!(
            image::load_from_memory(&optimized.data)
                .unwrap()
                .into_rgb8(),
            source
        );
    }

    #[test]
    fn flat_ui_png_prefers_compact_lossless_over_lossy() {
        let source = RgbImage::from_fn(480, 480, |x, y| {
            if (y % 48) < 2 {
                Rgb([232, 235, 240])
            } else if (x / 12 + y / 48) % 5 == 0 && (14..=26).contains(&(y % 48)) {
                let shade = ((x * 13 + y * 7) % 180) as u8;
                Rgb([shade, shade.saturating_add(12), shade.saturating_add(24)])
            } else {
                Rgb([255, 255, 255])
            }
        });
        assert!(matches!(
            smooth_image_mode(&source),
            Some(SmoothDecision::PreferLossless(Mode::Lossless))
        ));
        let output = compress(
            DynamicImage::ImageRgb8(source.clone()),
            None,
            CompressOptions {
                preset: Quality::Balanced,
                source_bytes: Some(80_000),
                must_shrink: false,
                source_is_lossy: false,
            },
        )
        .unwrap();
        assert_eq!(output.mode, Mode::Lossless);
        assert_eq!(
            image::load_from_memory(&output.data).unwrap().into_rgb8(),
            source
        );
    }

    #[test]
    fn must_shrink_complex_image_skips_lossless_fallback_when_lossy_too_large() {
        let noisy = RgbImage::from_fn(256, 256, |x, y| {
            let v =
                ((x.wrapping_mul(73) ^ y.wrapping_mul(197)).wrapping_mul(2654435761) >> 24) as u8;
            Rgb([v, v.wrapping_mul(5), v.wrapping_mul(11)])
        });
        let output = compress(
            DynamicImage::ImageRgb8(noisy),
            None,
            CompressOptions {
                preset: Quality::Balanced,
                source_bytes: Some(500),
                must_shrink: true,
                source_is_lossy: false,
            },
        )
        .unwrap();
        assert!(matches!(output.mode, Mode::Lossy(_)));
        assert!(output.data.len() >= 500);
    }

    #[test]
    fn opaque_rgba_preserves_icc_and_avoids_alpha_chunk_in_lossy_output() {
        let source = RgbaImage::from_fn(256, 192, |x, y| {
            let wave = (((x as f32 * 0.08).sin() + (y as f32 * 0.07).cos()) * 32.0) as i32;
            let noise = ((x.wrapping_mul(374761393) ^ y.wrapping_mul(668265263))
                .wrapping_mul(1274126177)
                >> 28) as i32
                - 8;
            Rgba([
                (120 + (x / 3) as i32 + wave + noise).clamp(0, 255) as u8,
                (110 + (y / 3) as i32 + wave / 2 + noise).clamp(0, 255) as u8,
                (150 - wave / 2 + noise).clamp(0, 255) as u8,
                255,
            ])
        });
        let mut profile = vec![0u8; 40];
        profile[16..20].copy_from_slice(b"RGB ");
        let output = compress(
            DynamicImage::ImageRgba8(source),
            Some(&profile),
            test_options(Quality::Balanced),
        )
        .unwrap();
        assert!(matches!(output.mode, Mode::Lossy(_)));
        let mut decoder = WebPDecoder::new(Cursor::new(&output.data)).unwrap();
        assert!(!decoder.has_alpha());
        assert_eq!(
            decoder.icc_profile().unwrap().as_deref(),
            Some(profile.as_slice())
        );
    }
}

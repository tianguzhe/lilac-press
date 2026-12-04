use std::{borrow::Cow, io::Cursor};

use image::{DynamicImage, ImageBuffer, Pixel, RgbImage};
use image_webp::{ColorType, WebPDecoder, WebPEncoder};
use webp_lossy::{Config, Encoder};
use webp_rust::encoder::{LosslessEncodingConfig, encode_lossless_rgba_to_webp_with_config};

#[path = "webp_alpha.rs"]
mod alpha;

const MIN_OPTIMIZED_LOSSLESS_PIXELS: u64 = 256;
const LARGE_LOSSLESS_PIXELS: u64 = 4_000_000;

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

    fn limits(self) -> ([u8; 3], f32, u8) {
        match self {
            Self::Balanced => ([75, 84, 95], 8.0, 24),
            Self::Smaller => ([60, 75, 88], 10.0, 29),
        }
    }

    fn method(self) -> u8 {
        match self {
            // Balanced favors throughput; Smaller keeps method 3 for substantially smaller q=60 photos.
            Self::Balanced => 2,
            Self::Smaller => 3,
        }
    }

    fn lossless_z_level(self, width: u32, height: u32) -> u8 {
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

pub fn compress(
    image: DynamicImage,
    profile: Option<&[u8]>,
    options: CompressOptions,
) -> Result<Encoding, String> {
    let preset = options.preset;
    let mut rgb = if image.color().has_alpha() {
        let rgba = image.into_rgba8();
        if rgba.pixels().any(|pixel| pixel[3] != 255) {
            // Keep exact colors for solid artwork and masks. A detailed image
            // can compress its RGB channels independently of the alpha plane.
            let mut visible_colors = rgba
                .pixels()
                .filter(|pixel| pixel[3] != 0)
                .map(|pixel| [pixel[0], pixel[1], pixel[2]]);
            let solid_color = visible_colors
                .next()
                .is_none_or(|first| visible_colors.all(|color| color == first));
            if !solid_color && rgba.width().max(rgba.height()) <= 16_383 {
                match try_lossy(
                    &clean_transparent_rgb(&rgba),
                    ColorType::Rgba8,
                    profile,
                    options,
                )? {
                    LossyOutcome::Selected(candidate) => return Ok(candidate),
                    LossyOutcome::TooLarge(smallest) if options.must_shrink => {
                        // Already exceeds source size even at lowered lossy quality; skip costly
                        // lossless fallback for complex RGBA photos.
                        return Ok(smallest);
                    }
                    LossyOutcome::QualityFailed | LossyOutcome::TooLarge(_) => {}
                }
            }
            return encode(
                rgba.as_raw(),
                rgba.dimensions(),
                ColorType::Rgba8,
                profile,
                Mode::Lossless,
                preset,
            );
        }
        DynamicImage::ImageRgba8(rgba).into_rgb8()
    } else {
        image.into_rgb8()
    };

    if rgb.width().max(rgb.height()) > 16_383 {
        return encode(
            rgb.as_raw(),
            rgb.dimensions(),
            ColorType::Rgb8,
            profile,
            Mode::Lossless,
            preset,
        );
    }

    let smooth = smooth_image_mode(&rgb);
    match smooth {
        Some(SmoothDecision::Protected(mode)) => {
            if mode == Mode::NearLossless {
                quantize_near_lossless(&mut rgb);
            }
            return encode(
                rgb.as_raw(),
                rgb.dimensions(),
                ColorType::Rgb8,
                profile,
                mode,
                preset,
            );
        }
        Some(SmoothDecision::PreferLossless(mode))
            // Lossy sources (e.g. white-background JPEG screenshots) carry DCT noise that
            // bloats lossless WebP. Prefer lossy when quality checks pass.
            if !options.source_is_lossy =>
        {
            let lossless_pixels = if mode == Mode::NearLossless {
                let mut quantized = rgb.clone();
                quantize_near_lossless(&mut quantized);
                Cow::Owned(quantized)
            } else {
                Cow::Borrowed(&rgb)
            };
            let lossless = encode(
                lossless_pixels.as_raw(),
                lossless_pixels.dimensions(),
                ColorType::Rgb8,
                profile,
                mode,
                preset,
            )?;
            let pixel_count = u64::from(rgb.width()).saturating_mul(u64::from(rgb.height()));
            let grew_over_source = options
                .source_bytes
                .is_some_and(|size| lossless.data.len() as u64 >= size);
            // Accept lossless directly when it already shrank below source and is compact (<=1 bpp),
            // which is typical of crisp UI/table screenshots and flat graphics.
            let compact_lossless = (lossless.data.len() as u64).saturating_mul(8) <= pixel_count;
            if !grew_over_source && compact_lossless {
                return Ok(lossless);
            }
            if let LossyOutcome::Selected(candidate) =
                try_lossy(&rgb, ColorType::Rgb8, profile, options)?
                && candidate.data.len() < lossless.data.len()
            {
                return Ok(candidate);
            }
            return Ok(lossless);
        }
        Some(SmoothDecision::PreferLossless(_)) | None => {}
    }

    match try_lossy(&rgb, ColorType::Rgb8, profile, options)? {
        LossyOutcome::Selected(candidate) => return Ok(candidate),
        LossyOutcome::TooLarge(smallest) if options.must_shrink && smooth.is_none() => {
            // For non-smooth photos where even the lowered-quality lossy attempt cannot fit
            // under source_bytes, lossless WebP will be far larger; return immediately so the
            // caller skips without wasting seconds encoding a huge lossless image.
            return Ok(smallest);
        }
        LossyOutcome::QualityFailed | LossyOutcome::TooLarge(_) => {}
    }
    encode(
        rgb.as_raw(),
        rgb.dimensions(),
        ColorType::Rgb8,
        profile,
        Mode::Lossless,
        preset,
    )
}

fn quantize_near_lossless(rgb: &mut RgbImage) {
    // Reduce variation by one RGB level without chroma subsampling.
    // Preserve the white endpoint of ramps and solid backgrounds.
    for value in rgb.iter_mut() {
        if *value != 255 {
            *value = (*value + 1) & !1;
        }
    }
}

fn clean_transparent_rgb(rgba: &image::RgbaImage) -> Cow<'_, image::RgbaImage> {
    let has_transparent = rgba
        .as_raw()
        .as_chunks::<4>()
        .0
        .iter()
        .any(|pixel| pixel[3] == 0);
    if !has_transparent {
        return Cow::Borrowed(rgba);
    }
    let (width, height) = rgba.dimensions();
    let w = width as usize;
    let h = height as usize;
    let src = rgba.as_raw();
    let mut dst = src.to_vec();
    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            if src[idx + 3] != 0 {
                continue;
            }
            // Bleed adjacent visible RGB into fully transparent border pixels so 4:2:0
            // chroma subsampling avoids dark halos, and zero out interior transparent pixels.
            let mut r_sum = 0u32;
            let mut g_sum = 0u32;
            let mut b_sum = 0u32;
            let mut count = 0u32;
            for (nx, ny) in [
                (x.wrapping_sub(1), y),
                (x + 1, y),
                (x, y.wrapping_sub(1)),
                (x, y + 1),
            ] {
                if nx < w && ny < h {
                    let nidx = (ny * w + nx) * 4;
                    if src[nidx + 3] != 0 {
                        r_sum += u32::from(src[nidx]);
                        g_sum += u32::from(src[nidx + 1]);
                        b_sum += u32::from(src[nidx + 2]);
                        count += 1;
                    }
                }
            }
            dst[idx] = r_sum.checked_div(count).unwrap_or(0) as u8;
            dst[idx + 1] = g_sum.checked_div(count).unwrap_or(0) as u8;
            dst[idx + 2] = b_sum.checked_div(count).unwrap_or(0) as u8;
        }
    }
    Cow::Owned(
        image::RgbaImage::from_raw(width, height, dst)
            .expect("cleaned buffer preserves dimensions"),
    )
}

enum LossyOutcome {
    Selected(Encoding),
    QualityFailed,
    TooLarge(Encoding),
}

fn try_lossy<P: Pixel<Subpixel = u8>>(
    source: &ImageBuffer<P, Vec<u8>>,
    color: ColorType,
    profile: Option<&[u8]>,
    options: CompressOptions,
) -> Result<LossyOutcome, String> {
    let (quality_steps, mean_limit, local_limit) = options.preset.limits();
    let size_retry = [quality_steps[0] - 6];
    let mut qualities = quality_steps.as_slice();
    let alpha_optimizer = alpha::Optimizer::default();
    let smaller_than_source = |data: &[u8]| {
        options
            .source_bytes
            .is_none_or(|size| (data.len() as u64) < size)
    };
    let fits = |data: &[u8]| !options.must_shrink || smaller_than_source(data);
    let mut passing_oversized: Option<Encoding> = None;
    let mut fallback_lossy: Option<Encoding> = None;
    let mut smallest_lossy: Option<Encoding> = None;
    let mut decode_scratch = Vec::new();
    let mut rejected_for_size = false;
    let record_lossy = |candidate: Encoding,
                        fallback_lossy: &mut Option<Encoding>,
                        smallest_lossy: &mut Option<Encoding>| {
        if smaller_than_source(&candidate.data) {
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
        let mut candidate = encode(
            source.as_raw(),
            source.dimensions(),
            color,
            profile,
            Mode::Lossy(quality),
            options.preset,
        )?;
        if color == ColorType::Rgba8
            && let Some(data) =
                alpha_optimizer.optimize(&candidate.data, source.as_raw(), source.dimensions())
            && fits(&data)
        {
            match check_quality_with_scratch(
                source,
                &data,
                mean_limit,
                local_limit,
                &mut decode_scratch,
            ) {
                Ok(QualityCheck::Pass) => {
                    candidate.data = data;
                    if smaller_than_source(&candidate.data) {
                        return Ok(LossyOutcome::Selected(candidate));
                    }
                    if quality == quality_steps[0] {
                        passing_oversized = Some(candidate);
                        qualities = &size_retry;
                        continue;
                    }
                    return Ok(LossyOutcome::Selected(candidate));
                }
                // Rewriting ALPH leaves the color data unchanged.
                Ok(QualityCheck::ColorMismatch) => {
                    if options.source_is_lossy && !options.must_shrink {
                        record_lossy(
                            Encoding {
                                data,
                                mode: candidate.mode,
                            },
                            &mut fallback_lossy,
                            &mut smallest_lossy,
                        );
                    }
                    continue;
                }
                Ok(QualityCheck::GeometryOrAlphaMismatch) | Err(_) => {}
            }
        }
        if fits(&candidate.data) {
            if check_quality_with_scratch(
                source,
                &candidate.data,
                mean_limit,
                local_limit,
                &mut decode_scratch,
            )? == QualityCheck::Pass
            {
                if smaller_than_source(&candidate.data) {
                    return Ok(LossyOutcome::Selected(candidate));
                }
                if quality == quality_steps[0] {
                    passing_oversized = Some(candidate);
                    qualities = &size_retry;
                    continue;
                }
                return Ok(LossyOutcome::Selected(candidate));
            }
            if options.source_is_lossy && !options.must_shrink {
                record_lossy(candidate, &mut fallback_lossy, &mut smallest_lossy);
            }
            continue;
        }
        rejected_for_size = true;
        if smallest_lossy
            .as_ref()
            .is_none_or(|best| candidate.data.len() < best.data.len())
        {
            smallest_lossy = Some(candidate);
        }
        if quality == quality_steps[0] {
            // An already-small image gets one smaller attempt, using the same quality checks.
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
    if rejected_for_size && let Some(smallest) = smallest_lossy {
        return Ok(LossyOutcome::TooLarge(smallest));
    }
    Ok(LossyOutcome::QualityFailed)
}

fn encode(
    pixels: &[u8],
    (width, height): (u32, u32),
    color: ColorType,
    profile: Option<&[u8]>,
    mode: Mode,
    preset: Quality,
) -> Result<Encoding, String> {
    if let Mode::Lossy(quality) = mode {
        let config = Config::new(f32::from(quality)).with_method(preset.method());
        let mut encoder = Encoder::new(config);
        if let Some(profile) = profile {
            encoder.set_icc_profile(profile.to_vec());
        }
        let result = match color {
            ColorType::Rgb8 => encoder.encode_rgb(width, height, pixels),
            ColorType::Rgba8 => encoder.encode_rgba(width, height, pixels),
            _ => unreachable!("lossy images are prepared as RGB or RGBA"),
        };
        let data = result.map_err(|error| format!("WebP 编码失败：{error}"))?;
        return Ok(Encoding { data, mode });
    }

    let pixel_count = u64::from(width).saturating_mul(u64::from(height));
    if pixel_count >= MIN_OPTIMIZED_LOSSLESS_PIXELS
        && let Some(data) = encode_optimized_lossless(
            pixels,
            width,
            height,
            color,
            profile,
            preset.lossless_z_level(width, height),
        )
    {
        return Ok(Encoding { data, mode });
    }

    let mut data = Vec::new();
    let mut encoder = WebPEncoder::new(&mut data);
    if let Some(profile) = profile {
        encoder.set_icc_profile(profile.to_vec());
    }
    encoder
        .encode(pixels, width, height, color)
        .map_err(|error| format!("WebP 编码失败：{error}"))?;
    Ok(Encoding { data, mode })
}

fn encode_optimized_lossless(
    pixels: &[u8],
    width: u32,
    height: u32,
    color: ColorType,
    profile: Option<&[u8]>,
    z_level: u8,
) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return None;
    }
    let rgba = match color {
        ColorType::Rgb8 => {
            let chunks = pixels.as_chunks::<3>().0;
            let mut buffer = Vec::with_capacity(chunks.len().saturating_mul(4));
            for &[r, g, b] in chunks {
                buffer.extend_from_slice(&[r, g, b, 255]);
            }
            Cow::Owned(buffer)
        }
        ColorType::Rgba8 => Cow::Borrowed(pixels),
        _ => return None,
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
    let expected = if decoder.has_alpha() {
        rgba.as_ref()
    } else if color == ColorType::Rgb8 {
        pixels
    } else {
        return None;
    };
    let mut decoded = vec![0; expected.len()];
    decoder.read_image(&mut decoded).ok()?;
    (decoded == expected).then_some(data)
}

fn wrap_vp8l_with_icc(webp: &[u8], width: u32, height: u32, profile: &[u8]) -> Option<Vec<u8>> {
    if width == 0 || height == 0 || width > (1 << 24) || height > (1 << 24) {
        return None;
    }
    if webp.get(..4)? != b"RIFF" || webp.get(8..12)? != b"WEBP" {
        return None;
    }
    let mut offset = 12;
    let mut vp8l_payload = None;
    while let Some(header) = webp.get(offset..offset + 8) {
        let length = u32::from_le_bytes(header[4..].try_into().ok()?) as usize;
        let start = offset + 8;
        let end = start.checked_add(length)?;
        if end > webp.len() {
            return None;
        }
        if &header[..4] == b"VP8L" {
            vp8l_payload = Some(&webp[start..end]);
            break;
        }
        let next = end.checked_add(length % 2)?;
        if next > webp.len() {
            return None;
        }
        offset = next;
    }
    let payload = vp8l_payload?;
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
    // Include the last row and column to check partially filled codec blocks.
    let columns = (0..w_last)
        .step_by((width / 80).max(1) as usize)
        .chain(valid.then_some(w_last));
    (0..h_last)
        .step_by((height / 80).max(1) as usize)
        .chain(valid.then_some(h_last))
        .flat_map(move |y| columns.clone().map(move |x| (x, y)))
}

fn color_difference(a: &[u8; 3], b: &[u8; 3]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

fn neighborhood_step<P: Pixel<Subpixel = u8>>(
    image: &ImageBuffer<P, Vec<u8>>,
    x: u32,
    y: u32,
) -> u8 {
    let pixel = image.get_pixel(x, y).to_rgb().0;
    let right = image
        .get_pixel((x + 1).min(image.width() - 1), y)
        .to_rgb()
        .0;
    let below = image
        .get_pixel(x, (y + 1).min(image.height() - 1))
        .to_rgb()
        .0;
    color_difference(&pixel, &right).max(color_difference(&pixel, &below))
}

fn is_dark(pixel: &[u8; 3]) -> bool {
    pixel.iter().all(|&value| value < 80)
}

#[derive(Debug, PartialEq, Eq)]
enum SmoothDecision {
    Protected(Mode),
    PreferLossless(Mode),
}

fn smooth_image_mode(image: &RgbImage) -> Option<SmoothDecision> {
    let mut samples = 0;
    let mut smooth = 0;
    let mut exact_flat = 0;
    let mut smooth_in_shadows = 0;
    let mut gradual_changes = 0;
    for (x, y) in sample_coordinates(image.dimensions()) {
        samples += 1;
        let step = neighborhood_step(image, x, y);
        if step == 0 {
            exact_flat += 1;
        }
        if step <= 3 {
            smooth += 1;
            smooth_in_shadows += usize::from(is_dark(&image.get_pixel(x, y).0));
            gradual_changes += usize::from(step > 0);
        }
    }
    if samples == 0 {
        return None;
    }
    let mode = if gradual_changes * 20 >= samples {
        Mode::NearLossless
    } else {
        Mode::Lossless
    };
    // VP8 quantization and chroma subsampling are especially visible in dark gradients.
    if smooth * 4 >= samples * 3 && smooth_in_shadows * 2 >= samples {
        return Some(SmoothDecision::Protected(mode));
    }
    // Screen/UI screenshots and flat artwork have large exact-flat areas (step == 0).
    if smooth * 100 >= samples * 95 || exact_flat * 100 >= samples * 65 {
        return Some(SmoothDecision::PreferLossless(mode));
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
enum QualityCheck {
    Pass,
    ColorMismatch,
    GeometryOrAlphaMismatch,
}

#[cfg(test)]
fn check_quality<P: Pixel<Subpixel = u8>>(
    source: &ImageBuffer<P, Vec<u8>>,
    data: &[u8],
    mean_limit: f32,
    local_limit: u8,
) -> Result<QualityCheck, String> {
    let mut scratch = Vec::new();
    check_quality_with_scratch(source, data, mean_limit, local_limit, &mut scratch)
}

fn check_quality_with_scratch<P: Pixel<Subpixel = u8>>(
    source: &ImageBuffer<P, Vec<u8>>,
    data: &[u8],
    mean_limit: f32,
    local_limit: u8,
    decoded: &mut Vec<u8>,
) -> Result<QualityCheck, String> {
    let check_error = |error| format!("无法检查 WebP 画质：{error}");
    let mut decoder = WebPDecoder::new(Cursor::new(data)).map_err(check_error)?;
    let has_alpha = P::CHANNEL_COUNT == 4;
    if source.dimensions() != decoder.dimensions() || has_alpha != decoder.has_alpha() {
        return Ok(QualityCheck::GeometryOrAlphaMismatch);
    }
    decoded.resize(source.as_raw().len(), 0);
    decoder.read_image(decoded).map_err(check_error)?;
    if has_alpha
        && source
            .as_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .zip(decoded.as_chunks::<4>().0.iter())
            .any(|(a, b)| a[3] != b[3])
    {
        return Ok(QualityCheck::GeometryOrAlphaMismatch);
    }
    let candidate = ImageBuffer::<P, &[u8]>::from_raw(source.width(), source.height(), decoded)
        .expect("decoded buffer has the source dimensions and channel count");

    if source.width() == 0 || source.height() == 0 {
        return Ok(QualityCheck::GeometryOrAlphaMismatch);
    }
    let mut samples = 0;
    let mut error_sum = 0;
    let mut local_errors = 0;
    let mut dark_errors = 0;
    let mut border_samples = 0;
    let mut border_errors = 0;
    let right = source.width() - 1;
    let bottom = source.height() - 1;
    for (x, y) in sample_coordinates(source.dimensions()) {
        let original = source.get_pixel(x, y).to_rgba().0;
        let output = candidate.get_pixel(x, y).to_rgb().0;
        let original_rgb = [original[0], original[1], original[2]];
        let alpha = original[3];
        // Alpha is identical, so the color error after compositing is scaled
        // by opacity regardless of the background behind the image.
        let error =
            (u16::from(color_difference(&original_rgb, &output)) * u16::from(alpha) + 127) / 255;
        samples += 1;
        error_sum += u32::from(error);
        local_errors += u32::from(error > u16::from(local_limit));
        if x == right || y == bottom {
            border_samples += 1;
            border_errors += u32::from(error > 32);
        }

        if alpha == 255 && is_dark(&original_rgb) && neighborhood_step(source, x, y) <= 3 {
            // Compare signed steps at native resolution so introduced band edges
            // and color shifts in shadows contribute even when mean error is low.
            let neighbors = [
                ((x + 1).min(source.width() - 1), y),
                (x, (y + 1).min(source.height() - 1)),
            ];
            let discontinuity = neighbors.into_iter().any(|(nx, ny)| {
                let original_neighbor = source.get_pixel(nx, ny).to_rgba().0;
                if original_neighbor[3] != 255 {
                    return false;
                }
                let output_neighbor = candidate.get_pixel(nx, ny).to_rgb().0;
                (0..3).any(|channel| {
                    let original_step =
                        i16::from(original_neighbor[channel]) - i16::from(original_rgb[channel]);
                    let output_step =
                        i16::from(output_neighbor[channel]) - i16::from(output[channel]);
                    (original_step - output_step).abs() > 6
                })
            });
            dark_errors += u32::from(error > 9 || discontinuity);
        }
    }

    let colors_pass = error_sum as f32 <= mean_limit * samples as f32
        && local_errors * 20 <= samples
        && dark_errors <= (samples / 100).max(4)
        && border_errors * 12 <= border_samples;
    Ok(if colors_pass {
        QualityCheck::Pass
    } else {
        QualityCheck::ColorMismatch
    })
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
        let encoding = encode(
            banded.as_raw(),
            banded.dimensions(),
            ColorType::Rgb8,
            None,
            Mode::Lossless,
            Quality::Balanced,
        )
        .unwrap();
        assert_eq!(
            check_quality(&source, &encoding.data, 8.0, 24).unwrap(),
            QualityCheck::ColorMismatch,
        );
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
    fn clean_transparent_rgb_bleeds_edges_and_zeros_interior() {
        let mut source = RgbaImage::from_pixel(5, 5, Rgba([200, 100, 50, 0]));
        source.put_pixel(2, 2, Rgba([40, 80, 120, 255]));
        let cleaned = clean_transparent_rgb(&source);

        // Visible pixel stays intact.
        assert_eq!(*cleaned.get_pixel(2, 2), Rgba([40, 80, 120, 255]));
        // 4-neighbors bleed visible RGB while staying fully transparent.
        for (x, y) in [(1, 2), (3, 2), (2, 1), (2, 3)] {
            assert_eq!(*cleaned.get_pixel(x, y), Rgba([40, 80, 120, 0]));
        }
        // Distant transparent interior pixel is zeroed.
        assert_eq!(*cleaned.get_pixel(0, 0), Rgba([0, 0, 0, 0]));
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
        let cleaned = clean_transparent_rgb(&source);
        let encoding = encode(
            cleaned.as_raw(),
            cleaned.dimensions(),
            ColorType::Rgba8,
            None,
            Mode::Lossless,
            Quality::Balanced,
        )
        .unwrap();
        assert_eq!(
            check_quality(&source, &encoding.data, 8.0, 24).unwrap(),
            QualityCheck::Pass,
        );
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
        let optimized = encode(
            source.as_raw(),
            source.dimensions(),
            ColorType::Rgb8,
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
}

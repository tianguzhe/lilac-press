use std::io::Cursor;

use image_webp::{ColorType, WebPDecoder, WebPEncoder};
use webp_rust::encoder::{LosslessEncodingConfig, encode_lossless_rgba_to_vp8l_with_config};

/// Encodes the alpha plane of an RGBA image into a complete WebP `ALPH` chunk payload
/// (`[header_byte, compressed_or_raw_data...]`), verified once for exactness.
pub(super) fn encode_alpha_chunk(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let w = width as usize;
    let h = height as usize;
    let pixels = rgba.as_chunks::<4>().0;
    let Some(pixel_count) = w.checked_mul(h) else {
        return Err("图片尺寸超出范围".into());
    };
    if pixels.len() != pixel_count || width == 0 || height == 0 {
        return Err("Alpha 缓冲区尺寸不匹配".into());
    }

    let (filter, soft_edges) = choose_filter(pixels, w, h);
    let mut filtered = Vec::with_capacity(pixel_count);
    let mut green_rgba = Vec::with_capacity(rgba.len());
    apply_filter(pixels, w, h, filter, &mut filtered, &mut green_rgba);

    // Try webp-rust VP8L first (much smaller on hard masks via palette packing and on soft
    // gradients via LZ77 hash chains), verify once, and fall back to image-webp if needed.
    let z_level = u8::from(soft_edges);
    let vp8l_stream = encode_verified_webp_rust(width, height, &filtered, &green_rgba, z_level)
        .or_else(|| encode_fallback_image_webp(width, height, &filtered))
        .ok_or_else(|| "WebP Alpha 编码失败".to_string())?;

    // Header byte (RFC 9649 Section 2.7.1.2):
    // bits 0..2 = compression (0 = raw, 1 = lossless VP8L), bits 2..4 = filter (0..=3).
    if 1 + pixel_count < 1 + vp8l_stream.len() {
        let mut raw = Vec::with_capacity(1 + pixel_count);
        raw.push(0);
        raw.extend(pixels.iter().map(|pixel| pixel[3]));
        return Ok(raw);
    }

    let header = (filter << 2) | 1;
    let mut payload = Vec::with_capacity(1 + vp8l_stream.len());
    payload.push(header);
    payload.extend_from_slice(&vp8l_stream);
    Ok(payload)
}

/// Evaluates all 4 WebP ALPH filters (None, Horizontal, Vertical, Gradient) in a single
/// zero-allocation pass and also detects whether the mask has soft/antialiased edges.
fn choose_filter(pixels: &[[u8; 4]], width: usize, height: usize) -> (u8, bool) {
    let mut partial = 0usize;
    let mut costs = [0u64; 4];

    for y in 0..height {
        let row = y * width;
        let prev_row = row.wrapping_sub(width);
        for x in 0..width {
            let a = pixels[row + x][3];
            if a > 0 && a < 255 {
                partial += 1;
            }

            let left = if x > 0 { pixels[row + x - 1][3] } else { 0 };
            let above = if y > 0 { pixels[prev_row + x][3] } else { 0 };
            let diag = if x > 0 && y > 0 {
                pixels[prev_row + x - 1][3]
            } else {
                0
            };

            let p0 = 0u8;
            let (p1, p2, p3) = if y == 0 {
                if x == 0 {
                    (0, 0, 0)
                } else {
                    (left, left, left)
                }
            } else if x == 0 {
                (above, above, above)
            } else {
                let grad = (i16::from(left) + i16::from(above) - i16::from(diag)).clamp(0, 255) as u8;
                (left, above, grad)
            };

            costs[0] += u64::from((a.wrapping_sub(p0) as i8).unsigned_abs());
            costs[1] += u64::from((a.wrapping_sub(p1) as i8).unsigned_abs());
            costs[2] += u64::from((a.wrapping_sub(p2) as i8).unsigned_abs());
            costs[3] += u64::from((a.wrapping_sub(p3) as i8).unsigned_abs());
        }
    }

    // Hard masks (mostly 0 and 255) pack to 1-bit/2-bit VP8L palettes with filter=0 (None).
    let soft_edges = partial >= pixels.len().div_ceil(1024);
    if !soft_edges {
        return (0, false);
    }

    let best_filter = costs
        .iter()
        .enumerate()
        .min_by_key(|&(_, &cost)| cost)
        .map_or(3, |(idx, _)| idx as u8);
    (best_filter, true)
}

fn apply_filter(
    pixels: &[[u8; 4]],
    width: usize,
    height: usize,
    filter: u8,
    filtered: &mut Vec<u8>,
    green_rgba: &mut Vec<u8>,
) {
    if filter == 0 {
        for pixel in pixels {
            let v = pixel[3];
            filtered.push(v);
            green_rgba.extend_from_slice(&[0, v, 0, 255]);
        }
        return;
    }

    for y in 0..height {
        let row = y * width;
        let prev_row = row.wrapping_sub(width);
        for x in 0..width {
            let a = pixels[row + x][3];
            let pred = if y == 0 {
                if x == 0 {
                    0
                } else {
                    pixels[row + x - 1][3]
                }
            } else if x == 0 {
                pixels[prev_row][3]
            } else {
                match filter {
                    1 => pixels[row + x - 1][3],
                    2 => pixels[prev_row + x][3],
                    _ => {
                        let left = i16::from(pixels[row + x - 1][3]);
                        let above = i16::from(pixels[prev_row + x][3]);
                        let diag = i16::from(pixels[prev_row + x - 1][3]);
                        (left + above - diag).clamp(0, 255) as u8
                    }
                }
            };
            let residual = a.wrapping_sub(pred);
            filtered.push(residual);
            green_rgba.extend_from_slice(&[0, residual, 0, 255]);
        }
    }
}

fn encode_verified_webp_rust(
    width: u32,
    height: u32,
    expected_green: &[u8],
    green_rgba: &[u8],
    z_level: u8,
) -> Option<Vec<u8>> {
    let vp8l = encode_lossless_rgba_to_vp8l_with_config(
        width as usize,
        height as usize,
        green_rgba,
        &LosslessEncodingConfig { z_level },
    )
    .ok()?;
    if vp8l.len() < 5 || vp8l[0] != 0x2f {
        return None;
    }

    // Verify once by wrapping the VP8L payload in a minimal RIFF/WEBP container.
    let pad = vp8l.len() % 2;
    let riff_len = u32::try_from(4 + 8 + vp8l.len() + pad).ok()?;
    let vp8l_len = u32::try_from(vp8l.len()).ok()?;
    let mut container = Vec::with_capacity(20 + vp8l.len() + pad);
    container.extend_from_slice(b"RIFF");
    container.extend_from_slice(&riff_len.to_le_bytes());
    container.extend_from_slice(b"WEBP");
    container.extend_from_slice(b"VP8L");
    container.extend_from_slice(&vp8l_len.to_le_bytes());
    container.extend_from_slice(&vp8l);
    if pad == 1 {
        container.push(0);
    }

    let mut decoder = WebPDecoder::new(Cursor::new(&container)).ok()?;
    if decoder.dimensions() != (width, height) {
        return None;
    }
    let channels = if decoder.has_alpha() { 4usize } else { 3usize };
    let mut decoded = vec![0u8; expected_green.len().checked_mul(channels)?];
    decoder.read_image(&mut decoded).ok()?;
    let matches = expected_green
        .iter()
        .enumerate()
        .all(|(i, &g)| decoded[i * channels + 1] == g);
    matches.then(|| vp8l[5..].to_vec())
}

fn encode_fallback_image_webp(width: u32, height: u32, filtered: &[u8]) -> Option<Vec<u8>> {
    let mut webp = Vec::new();
    WebPEncoder::new(&mut webp)
        .encode(filtered, width, height, ColorType::L8)
        .ok()?;
    let vp8l = find_chunk(&webp, b"VP8L")?;
    if vp8l.len() < 5 || vp8l[0] != 0x2f {
        return None;
    }
    Some(vp8l[5..].to_vec())
}

fn find_chunk<'a>(webp: &'a [u8], fourcc: &[u8; 4]) -> Option<&'a [u8]> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};
    use webp_lossy::{Config, Encoder};

    fn mux_with_alpha(width: u32, height: u32, vp8: &[u8], alph: &[u8]) -> Vec<u8> {
        let mut chunks = Vec::new();
        let mut push_chunk = |fourcc: &[u8; 4], payload: &[u8]| {
            chunks.extend_from_slice(fourcc);
            chunks.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            chunks.extend_from_slice(payload);
            if payload.len() % 2 == 1 {
                chunks.push(0);
            }
        };
        let mut vp8x = [0u8; 10];
        vp8x[0] = 0x10;
        vp8x[4..7].copy_from_slice(&(width - 1).to_le_bytes()[..3]);
        vp8x[7..10].copy_from_slice(&(height - 1).to_le_bytes()[..3]);
        push_chunk(b"VP8X", &vp8x);
        push_chunk(b"ALPH", alph);
        push_chunk(b"VP8 ", vp8);
        let mut out = Vec::with_capacity(12 + chunks.len());
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((chunks.len() + 4) as u32).to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(&chunks);
        out
    }

    #[test]
    fn encodes_hard_horizontal_vertical_and_gradient_alpha_exactly() {
        let cases: [(&str, RgbaImage); 4] = [
            (
                "hard_mask",
                RgbaImage::from_fn(64, 48, |x, y| {
                    let a = if ((x / 8) + (y / 8)) % 2 == 0 { 255 } else { 0 };
                    Rgba([100, 120, 180, a])
                }),
            ),
            (
                "horizontal_fade",
                RgbaImage::from_fn(65, 43, |x, _| Rgba([100, 120, 180, (x * 4).min(255) as u8])),
            ),
            (
                "vertical_fade",
                RgbaImage::from_fn(43, 65, |_, y| Rgba([100, 120, 180, (y * 4).min(255) as u8])),
            ),
            (
                "radial_soft",
                RgbaImage::from_fn(63, 59, |x, y| {
                    let a = (((x * 3 + y * 5) / 2) % 256) as u8;
                    Rgba([x as u8 * 3, y as u8 * 4, 160, a])
                }),
            ),
        ];

        for (name, source) in cases {
            let (w, h) = source.dimensions();
            let rgb: Vec<u8> = source
                .pixels()
                .flat_map(|p| [p[0], p[1], p[2]])
                .collect();
            let vp8_webp = Encoder::new(Config::new(75.0).with_method(2))
                .encode_rgb(w, h, &rgb)
                .unwrap();
            let vp8 = find_chunk(&vp8_webp, b"VP8 ").unwrap();
            let alph = encode_alpha_chunk(source.as_raw(), w, h).unwrap();
            let webp = mux_with_alpha(w, h, vp8, &alph);
            let decoded = image::load_from_memory(&webp).unwrap().into_rgba8();
            assert_eq!(decoded.dimensions(), (w, h), "{name}");
            assert!(
                source
                    .pixels()
                    .zip(decoded.pixels())
                    .all(|(s, d)| s[3] == d[3]),
                "alpha mismatch on {name}"
            );
        }
    }
}

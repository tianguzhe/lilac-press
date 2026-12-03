use std::{cell::OnceCell, ops::Range};

use webp_rust::encoder::{LosslessEncodingConfig, encode_lossless_rgba_to_vp8l_with_config};

#[derive(Default)]
pub(super) struct Optimizer {
    replacement: OnceCell<Option<Vec<u8>>>,
}

impl Optimizer {
    pub(super) fn optimize(
        &self,
        webp: &[u8],
        rgba: &[u8],
        (width, height): (u32, u32),
    ) -> Option<Vec<u8>> {
        let payload = alpha_payload(webp)?;
        // Small chunks rarely justify a second lossless encode.
        if payload.len() <= 1024 {
            return None;
        }
        // The same pixels are used if the color encoder retries at another quality.
        let replacement = self
            .replacement
            .get_or_init(|| encode_alpha(rgba, width as usize, height as usize))
            .as_ref()?;
        let previous_length = payload.len().next_multiple_of(2);
        let new_length = replacement.len().next_multiple_of(2);
        if new_length >= previous_length {
            return None;
        }
        Some(replace_alpha(webp, payload, replacement))
    }
}

fn replace_alpha(webp: &[u8], payload: Range<usize>, replacement: &[u8]) -> Vec<u8> {
    let previous_end = payload.end.next_multiple_of(2);
    let new_length = replacement.len().next_multiple_of(2);
    let mut output = Vec::with_capacity(webp.len() - (previous_end - payload.start) + new_length);
    output.extend_from_slice(&webp[..payload.start - 4]);
    output.extend_from_slice(&(replacement.len() as u32).to_le_bytes());
    output.extend_from_slice(replacement);
    if replacement.len() % 2 == 1 {
        output.push(0);
    }
    output.extend_from_slice(&webp[previous_end..]);
    let riff_length = (output.len() - 8) as u32;
    output[4..8].copy_from_slice(&riff_length.to_le_bytes());
    output
}

fn alpha_payload(webp: &[u8]) -> Option<Range<usize>> {
    if webp.get(..4)? != b"RIFF" || webp.get(8..12)? != b"WEBP" {
        return None;
    }
    let mut offset = 12;
    while let Some(header) = webp.get(offset..offset + 8) {
        let length = u32::from_le_bytes(header[4..].try_into().ok()?) as usize;
        let start = offset + 8;
        let end = start.checked_add(length)?;
        offset = end.checked_add(length % 2)?;
        if offset > webp.len() {
            return None;
        }
        if header[..4] == *b"ALPH" {
            return Some(start..end);
        }
    }
    None
}

fn encode_alpha(rgba: &[u8], width: usize, height: usize) -> Option<Vec<u8>> {
    let pixels = rgba.as_chunks::<4>().0;
    if pixels.len() != width.checked_mul(height)? {
        return None;
    }
    let partial = pixels
        .iter()
        .filter(|pixel| pixel[3] > 0 && pixel[3] < 255)
        .count();
    // Direct encoding favors hard masks. The gradient filter reduces residuals for
    // masks with enough intermediate opacity, such as antialiased rounded edges.
    let use_gradient = partial >= pixels.len().div_ceil(1024);
    let mut green = Vec::with_capacity(rgba.len());
    for (i, pixel) in pixels.iter().enumerate() {
        let opacity = pixel[3];
        let prediction = if use_gradient {
            predict_gradient(pixels, width, i)
        } else {
            0
        };
        green.extend_from_slice(&[0, opacity.wrapping_sub(prediction), 0, 255]);
    }
    let config = LosslessEncodingConfig {
        z_level: u8::from(use_gradient),
    };
    let lossless = encode_lossless_rgba_to_vp8l_with_config(width, height, &green, &config).ok()?;

    // ALPH stores the VP8L stream without its five-byte still-image header.
    // Bit 0 selects lossless compression and bits 2–3 select the alpha filter.
    let header = if use_gradient { 0b1101 } else { 0b0001 };
    let stream = lossless.get(5..)?;
    let mut payload = Vec::with_capacity(1 + stream.len());
    payload.push(header);
    payload.extend_from_slice(stream);
    Some(payload)
}

fn predict_gradient(pixels: &[[u8; 4]], width: usize, index: usize) -> u8 {
    if index == 0 {
        0
    } else if index < width {
        pixels[index - 1][3]
    } else if index.is_multiple_of(width) {
        pixels[index - width][3]
    } else {
        let left = i16::from(pixels[index - 1][3]);
        let above = i16::from(pixels[index - width][3]);
        let diagonal = i16::from(pixels[index - width - 1][3]);
        (left + above - diagonal).clamp(0, 255) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};
    use webp_lossy::{Config, Encoder};

    #[test]
    fn rewrites_alpha_without_changing_decoded_pixels() {
        for soft_edges in [false, true] {
            let source = RgbaImage::from_fn(43, 39, |x, y| {
                let alpha = if x < 12 {
                    0
                } else if soft_edges && x < 24 {
                    ((x - 12) * 21) as u8
                } else {
                    255
                };
                Rgba([x as u8 * 4, y as u8 * 5, 160, alpha])
            });
            let bytes = Encoder::new(Config::new(70.0).with_method(2))
                .encode_rgba(source.width(), source.height(), source.as_raw())
                .unwrap();
            let mut raw_alpha = vec![0];
            raw_alpha.extend(source.pixels().map(|pixel| pixel[3]));
            let raw = replace_alpha(&bytes, alpha_payload(&bytes).unwrap(), &raw_alpha);
            let optimized = Optimizer::default()
                .optimize(&raw, source.as_raw(), source.dimensions())
                .unwrap();
            assert!(optimized.len() < raw.len());
            assert_eq!(
                image::load_from_memory(&optimized).unwrap().into_rgba8(),
                image::load_from_memory(&bytes).unwrap().into_rgba8(),
            );
        }
    }
}

//! Pointer pictures from Windows' masks, with the pixels Windows *inverts*
//! made visible.
//!
//! A monochrome Windows pointer (the text I-beam above all) has pixels that
//! flip the colour under them (AND = 1, XOR = 1), so Windows shows it on any
//! background. A viewer draws the pointer as a CSS cursor, which cannot
//! invert: such pixels used to come out plain white and the I-beam vanished
//! over white text fields. They are now black with a one-pixel white outline
//! around them (as Chrome Remote Desktop does), visible on light and dark.
//!
//! Plain code (no Win32) so the tests run on every platform.

#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

const OPAQUE_BLACK: [u8; 4] = [0, 0, 0, 255];
const OPAQUE_WHITE: [u8; 4] = [255, 255, 255, 255];

/// RGBA from the pointer drawn on black and on white (both BGRA, the same
/// size): alpha from how much the background shows through, colour from the
/// picture on black. A pixel brighter on black than on white inverts.
pub(crate) fn rgba_from_black_and_white(
    black: &[u8],
    white: &[u8],
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    let pixels = (width * height) as usize;
    if black.len() != white.len() || black.len() != pixels * 4 {
        return None;
    }

    let mut rgba = Vec::with_capacity(black.len());
    let mut inverted = vec![false; pixels];
    let mut has_visible_pixel = false;
    for (i, (black_px, white_px)) in black.chunks_exact(4).zip(white.chunks_exact(4)).enumerate() {
        let [black_b, black_g, black_r] = [black_px[0], black_px[1], black_px[2]].map(u16::from);
        let [white_b, white_g, white_r] = [white_px[0], white_px[1], white_px[2]].map(u16::from);

        // Background colour flipped: light on black, dark on white.
        let flip = black_r.saturating_sub(white_r)
            + black_g.saturating_sub(white_g)
            + black_b.saturating_sub(white_b);
        if flip >= 3 * 128 {
            inverted[i] = true;
            has_visible_pixel = true;
            rgba.extend_from_slice(&OPAQUE_BLACK);
            continue;
        }

        let max_background_delta = white_r
            .saturating_sub(black_r)
            .max(white_g.saturating_sub(black_g))
            .max(white_b.saturating_sub(black_b));
        let alpha = 255u16.saturating_sub(max_background_delta);
        if alpha == 0 {
            rgba.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }

        has_visible_pixel = true;
        let unpremultiply = |c: u16| ((c * 255 + alpha / 2) / alpha).min(255) as u8;
        rgba.extend_from_slice(&[
            unpremultiply(black_r),
            unpremultiply(black_g),
            unpremultiply(black_b),
            alpha as u8,
        ]);
    }

    outline_inverted(&mut rgba, &inverted, width, height);
    has_visible_pixel.then_some(rgba)
}

/// RGBA from a monochrome pointer's mask bitmap (BGRA, `height` rows: the
/// AND plane above the XOR plane, each `height / 2` rows).
///
/// AND XOR: 0 0 black, 0 1 white, 1 0 transparent, 1 1 inverts.
pub(crate) fn rgba_from_and_xor_masks(mask_bgra: &[u8], width: u32, height: u32) -> Vec<u8> {
    let cursor_height = (height / 2) as usize;
    let width = width as usize;
    let row_len = width * 4;
    let mut rgba = vec![0u8; width * cursor_height * 4];
    let mut inverted = vec![false; width * cursor_height];
    if mask_bgra.len() < row_len * cursor_height * 2 {
        return rgba;
    }

    for y in 0..cursor_height {
        let and_row = &mask_bgra[y * row_len..(y + 1) * row_len];
        let xor_row = &mask_bgra[(y + cursor_height) * row_len..(y + cursor_height + 1) * row_len];
        for x in 0..width {
            let i = y * width + x;
            let pixel = match (and_row[x * 4] > 0, xor_row[x * 4] > 0) {
                (false, false) => OPAQUE_BLACK,
                (false, true) => OPAQUE_WHITE,
                (true, false) => continue,
                (true, true) => {
                    inverted[i] = true;
                    OPAQUE_BLACK
                }
            };
            rgba[i * 4..i * 4 + 4].copy_from_slice(&pixel);
        }
    }

    outline_inverted(&mut rgba, &inverted, width as u32, cursor_height as u32);
    rgba
}

/// Makes each transparent pixel next to an inverting one (8 neighbours)
/// opaque white.
fn outline_inverted(rgba: &mut [u8], inverted: &[bool], width: u32, height: u32) {
    if !inverted.iter().any(|&inv| inv) {
        return;
    }
    let (width, height) = (width as i64, height as i64);
    let mut outline = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let i = (y * width + x) as usize;
            if rgba[i * 4 + 3] != 0 {
                continue;
            }
            let next_to_inverted = (-1..=1).any(|dy| {
                (-1..=1).any(|dx| {
                    let (nx, ny) = (x + dx, y + dy);
                    (0..width).contains(&nx)
                        && (0..height).contains(&ny)
                        && inverted[(ny * width + nx) as usize]
                })
            });
            if next_to_inverted {
                outline.push(i);
            }
        }
    }
    for i in outline {
        rgba[i * 4..i * 4 + 4].copy_from_slice(&OPAQUE_WHITE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * width + x) * 4) as usize;
        rgba[i..i + 4].try_into().unwrap()
    }

    /// A 3x3 I-beam stub: the middle column inverts, the rest is transparent.
    #[test]
    fn inverting_pixels_become_black_with_a_white_outline() {
        let (w, h) = (3, 3);
        let mut black = vec![0u8; 9 * 4];
        let mut white = vec![255u8; 9 * 4];
        for y in 0..3 {
            let i = (y * 3 + 1) * 4;
            black[i..i + 3].copy_from_slice(&[255, 255, 255]);
            white[i..i + 3].copy_from_slice(&[0, 0, 0]);
        }
        let rgba = rgba_from_black_and_white(&black, &white, w, h).unwrap();
        for y in 0..3 {
            assert_eq!(px(&rgba, w, 1, y), OPAQUE_BLACK);
            assert_eq!(px(&rgba, w, 0, y), OPAQUE_WHITE);
            assert_eq!(px(&rgba, w, 2, y), OPAQUE_WHITE);
        }
    }

    #[test]
    fn colour_pointers_are_unchanged() {
        // One opaque red pixel, one half-transparent black, one transparent.
        let black = [0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let white = [0, 0, 255, 0, 128, 128, 128, 0, 255, 255, 255, 0];
        let rgba = rgba_from_black_and_white(&black, &white, 3, 1).unwrap();
        assert_eq!(px(&rgba, 3, 0, 0), [255, 0, 0, 255]);
        assert_eq!(px(&rgba, 3, 1, 0), [0, 0, 0, 127]);
        assert_eq!(px(&rgba, 3, 2, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn fully_transparent_is_none() {
        let black = [0u8; 4];
        let white = [255u8, 255, 255, 0];
        assert!(rgba_from_black_and_white(&black, &white, 1, 1).is_none());
    }

    #[test]
    fn monochrome_masks() {
        // 4x1 pointer: AND row then XOR row (BGRA, value in byte 0).
        let and = [0, 0, 1, 1];
        let xor = [0, 1, 0, 1];
        let mut mask = Vec::new();
        for v in and.iter().chain(xor.iter()) {
            mask.extend_from_slice(&[*v * 255, 0, 0, 0]);
        }
        let rgba = rgba_from_and_xor_masks(&mask, 4, 2);
        assert_eq!(px(&rgba, 4, 0, 0), OPAQUE_BLACK);
        assert_eq!(px(&rgba, 4, 1, 0), OPAQUE_WHITE);
        // Transparent, but next to the inverting pixel: outline.
        assert_eq!(px(&rgba, 4, 2, 0), OPAQUE_WHITE);
        assert_eq!(px(&rgba, 4, 3, 0), OPAQUE_BLACK);
    }

    #[test]
    fn short_mask_is_transparent_not_a_panic() {
        let rgba = rgba_from_and_xor_masks(&[0u8; 4], 2, 4);
        assert!(rgba.iter().all(|&b| b == 0));
    }
}

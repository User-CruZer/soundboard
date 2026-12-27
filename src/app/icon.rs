//! The app's icon: four pads, and one of them is lit. `cargo run --example make_icon` writes it to
//! `assets/icon.ico`, and `build.rs` puts that into the exe.

use super::theme;

/// How wide Windows wants it, in pixels: beside the clock and in a title at a scaling of 100,
/// 125, 150 and 200 %, in the taskbar, and where it shows files as big pictures.
pub const SIZES: [u32; 6] = [16, 20, 24, 32, 48, 256];

/// The picture, which is as high as it is wide. Each pixel is red, green, blue, and how solid it
/// is.
pub fn draw(size: u32) -> Vec<u8> {
    let whole = size as f32;
    // On whole pixels, or the small ones would be blurred.
    let edge = (whole / 12.0).round();
    let gap = 2.0 * (whole / 24.0).round();
    let pad = (whole - 2.0 * edge - gap) / 2.0;
    let far = edge + pad + gap;
    let unlit = theme::EDGE_HOVER;
    let pads = [
        (edge, edge, theme::WARM),
        (far, edge, unlit),
        (edge, far, unlit),
        (far, far, unlit),
    ];
    let mut picture = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
            let mut color = theme::CASE;
            for (left, top, lit) in pads {
                let share = share_of_square(x - left, y - top, pad, whole / 12.0);
                color = color.lerp_to_gamma(lit, share);
            }
            let solid = share_of_square(x, y, whole, whole * 3.0 / 16.0);
            picture.extend([
                color.r(),
                color.g(),
                color.b(),
                (solid * 255.0).round() as u8,
            ]);
        }
    }
    picture
}

/// How much of a pixel lies in a square with round corners, from 0 to 1. `x` and `y` are the
/// pixel's middle, seen from the square's upper left corner.
fn share_of_square(x: f32, y: f32, side: f32, corner: f32) -> f32 {
    // From where the corner's curve begins, outwards.
    let out = |at: f32| (at - side / 2.0).abs() - (side / 2.0 - corner);
    let (x, y) = (out(x), out(y));
    let outside = x.max(0.0).hypot(y.max(0.0)) + x.max(y).min(0.0) - corner;
    (0.5 - outside).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The colour in the middle of each pad: left and right above, then below.
    fn pads(size: u32) -> [[u8; 4]; 4] {
        let picture = draw(size);
        assert_eq!(picture.len(), (size * size * 4) as usize);
        let at = |x: u32, y: u32| {
            let start = ((y * size + x) * 4) as usize;
            picture[start..start + 4].try_into().unwrap()
        };
        let (near, far) = (size * 9 / 32, size * 23 / 32);
        [at(near, near), at(far, near), at(near, far), at(far, far)]
    }

    #[test]
    fn one_of_four_pads_is_lit() {
        for size in SIZES {
            let pads = pads(size);
            assert!(pads.iter().all(|pad| pad[3] == 255), "{size}: {pads:?}");
            let [lit, others @ ..] = pads;
            assert_ne!(lit, others[0], "{size}");
            assert!(
                others.iter().all(|pad| *pad == others[0]),
                "{size}: {pads:?}"
            );
        }
    }

    /// If this fails, `cargo run --example make_icon` makes the file anew.
    #[test]
    fn the_file_is_what_is_drawn_here() {
        let file = include_bytes!("../../assets/icon.ico");
        let number = |at: usize, bytes: usize| {
            let digits = file[at..at + bytes].iter().rev();
            digits.fold(0, |number, digit| number << 8 | *digit as usize)
        };
        // It says that it is an icon, and how many pictures it has.
        assert_eq!(
            [number(0, 2), number(2, 2), number(4, 2)],
            [0, 1, SIZES.len()]
        );
        for (entry, size) in SIZES.into_iter().enumerate() {
            let entry = 6 + 16 * entry;
            // 256 doesn't fit in one byte, so that is 0.
            assert_eq!(
                [number(entry, 1), number(entry + 1, 1)],
                [size as usize % 256; 2]
            );
            let start = number(entry + 12, 4);
            let picture = &file[start..start + number(entry + 8, 4)];
            let found = image::load_from_memory(picture).map(|picture| picture.into_rgba8());
            let pixels = match found {
                Ok(picture) => picture.into_raw(),
                // The small ones are bitmaps without the header of a file, upside down and with
                // blue first.
                Err(_) => {
                    let row = size as usize * 4;
                    let pixels = &picture[40..40 + row * size as usize];
                    let rows = pixels.chunks_exact(row).rev().flatten().copied();
                    let mut pixels: Vec<u8> = rows.collect();
                    for pixel in pixels.as_chunks_mut::<4>().0 {
                        pixel.swap(0, 2);
                    }
                    pixels
                }
            };
            assert!(pixels == draw(size), "{size} px");
        }
    }
}

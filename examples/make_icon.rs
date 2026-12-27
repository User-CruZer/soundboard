//! Writes `assets/icon.ico` from what `src/app/icon.rs` draws.

use image::{ImageFormat, RgbaImage};
use soundboard::app::icon::{SIZES, draw};
use std::io::Cursor;

fn main() {
    let pictures = SIZES.map(|size| match size {
        256 => as_png(size),
        _ => as_bitmap(size),
    });
    // What it is, and how many there are.
    let mut file = numbers(&[0, 1, SIZES.len() as u16]);
    let mut start = 6 + 16 * SIZES.len();
    for (size, picture) in SIZES.into_iter().zip(&pictures) {
        let side = size as u8; // 256 doesn't fit, and 0 means that one
        file.extend([side, side, 0, 0]);
        file.extend(numbers(&[1, 32])); // 32 bits for a pixel
        file.extend((picture.len() as u32).to_le_bytes());
        file.extend((start as u32).to_le_bytes());
        start += picture.len();
    }
    file.extend(pictures.concat());
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/icon.ico");
    std::fs::write(path, file).unwrap();
    println!("{path}");
}

fn numbers(numbers: &[u16]) -> Vec<u8> {
    numbers.iter().flat_map(|n| n.to_le_bytes()).collect()
}

fn as_png(size: u32) -> Vec<u8> {
    let picture = RgbaImage::from_raw(size, size, draw(size)).unwrap();
    let mut file = Cursor::new(Vec::new());
    picture.write_to(&mut file, ImageFormat::Png).unwrap();
    file.into_inner()
}

/// The older kind, which everything understands: from the last row to the first, with blue
/// first. After that come bits that say which pixels nothing shows of.
fn as_bitmap(size: u32) -> Vec<u8> {
    let picture = draw(size);
    let rows = || picture.chunks_exact(size as usize * 4).rev();
    let mut file = Vec::new();
    file.extend(40u32.to_le_bytes()); // the length of what comes before the pixels
    file.extend(size.to_le_bytes());
    file.extend((size * 2).to_le_bytes()); // the bits at the end count as well
    file.extend(numbers(&[1, 32]));
    file.extend([0; 24]);
    for [red, green, blue, solid] in rows().flat_map(|row| row.as_chunks().0) {
        file.extend([blue, green, red, solid]);
    }
    for row in rows() {
        // Each row has a multiple of 32 bits.
        let mut bits = vec![0u8; size.div_ceil(32) as usize * 4];
        for (x, [.., solid]) in row.as_chunks::<4>().0.iter().enumerate() {
            if *solid == 0 {
                bits[x / 8] |= 0x80 >> (x % 8);
            }
        }
        file.extend(bits);
    }
    file
}

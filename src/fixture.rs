use image::{Rgb, RgbImage};

/// A deterministic panning texture with fine detail and independently moving
/// striped panels. Consecutive frames change even on an otherwise idle machine.
pub struct Scene {
    texture: RgbImage,
}

impl Scene {
    pub fn new(w: u32, h: u32) -> Self {
        let texture = RgbImage::from_fn(w, h, |x, y| {
            let tile = ((x / 48) ^ (y / 32)) & 1;
            let grid = if x % 48 < 2 || y % 32 < 2 { 88 } else { 0 };
            Rgb([
                (30 + (x + 3 * y) % 120 + grid) as u8,
                (20 + (x / 6 + y / 3) % 140 + 34 * tile) as u8,
                (43 + (x ^ y) % 113 + 48 * tile + grid / 2) as u8,
            ])
        });
        Self { texture }
    }

    pub fn at(&self, n: u32) -> RgbImage {
        let (w, h) = self.texture.dimensions();
        let mut frame = RgbImage::new(w, h);
        let stride = w as usize * 3;
        let offset = (n * 7 % w) as usize * 3;
        let source = self.texture.as_raw();
        for (y, row) in frame.as_mut().chunks_exact_mut(stride).enumerate() {
            let start = ((y as u32 + n * 3) % h) as usize * stride;
            let (left, right) = source[start..start + stride].split_at(offset);
            row[..right.len()].copy_from_slice(right);
            row[right.len()..].copy_from_slice(left);
        }
        for i in 0..4 {
            let x = (n * (i + 3) + i * w / 4) % (w - w / 5);
            let y = (n * (9 - i) + i * h / 4) % (h - h / 6);
            for j in 0..h / 6 {
                let start = (y + j) as usize * stride + x as usize * 3;
                let end = start + (w / 5) as usize * 3;
                let shade = if j % 19 < 3 { 216 } else { 50 + i as u8 * 17 };
                frame.as_mut()[start..end].fill(shade);
            }
        }
        frame
    }
}

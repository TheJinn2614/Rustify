//! Pictures for the full-window cover screen, all made from a song's cover.

use std::f32::consts::TAU;

use image::imageops::{self, FilterType};
use image::{RgbImage, Rgba, RgbaImage};

use crate::backdrop;
use crate::theme::Rgb;

/// Blurred this much, the graphics card can scale it to any size.
const MIST: u32 = 160;
/// The glow's picture is this much wider than the cover it lies behind.
pub const GLOW_SPREAD: f32 = 2.3;
const GRAIN: u32 = 192;

pub struct Scene {
    /// The cover's colours, flowing into each other.
    pub mist: RgbImage,
    /// The same, fading out to all sides, to drift over it.
    pub cloud: RgbaImage,
    /// Light the cover seems to give off.
    pub glow: RgbaImage,
    pub accent: Rgb,
}

pub fn scene(cover: &RgbImage) -> Scene {
    let small = imageops::resize(cover, MIST, MIST, FilterType::Triangle);
    let blurred = imageops::fast_blur(&small, MIST as f32 * 0.075);
    let mut noise = Noise::default();
    let mist = RgbImage::from_fn(MIST, MIST, |x, y| {
        let pixel = deepen(blurred.get_pixel(x, y).0.map(f32::from));
        image::Rgb(pixel.map(|c| (c + noise.next()).round().clamp(0.0, 255.0) as u8))
    });

    let centre = MIST as f32 / 2.0;
    let cloud = RgbaImage::from_fn(MIST, MIST, |x, y| {
        // Turned over, so it isn't a copy of what it drifts across.
        let Some([r, g, b]) = mist.get_pixel_checked(MIST - 1 - x, y).map(|p| p.0) else {
            return Rgba([0; 4]);
        };
        let from_centre = (x as f32 - centre).hypot(y as f32 - centre) / centre;
        let alpha = smooth(1.0 - from_centre) * 255.0;
        Rgba([r, g, b, (alpha + noise.next()).clamp(0.0, 255.0) as u8])
    });

    // Blurring the cover with empty space around it gives its light a shape.
    let side = 96;
    let inner = (side as f32 / GLOW_SPREAD) as u32;
    let edge = (side - inner) / 2;
    let core = imageops::resize(cover, inner, inner, FilterType::Triangle);
    let shape = RgbaImage::from_fn(side, side, |x, y| {
        let at = (x.wrapping_sub(edge), y.wrapping_sub(edge));
        match core.get_pixel_checked(at.0, at.1) {
            // Multiplied by alpha, or the blur would mix in the black around it.
            Some(image::Rgb([r, g, b])) => Rgba([*r, *g, *b, 255]),
            None => Rgba([0; 4]),
        }
    });
    let mut glow = imageops::fast_blur(&shape, side as f32 * 0.095);
    for (x, y, pixel) in glow.enumerate_pixels_mut() {
        let [r, g, b, a] = pixel.0.map(f32::from);
        let whole = 255.0 / a.max(1.0);
        let vivid = saturate([r, g, b].map(|c| (c * whole).min(255.0)), 1.5);
        // Reaches nothing before the picture's edge, so the edge can't show.
        let margin = x.min(y).min(side - 1 - x).min(side - 1 - y) as f32;
        let fade = (margin / 10.0).min(1.0);
        let [r, g, b] = vivid.map(|c| (c * 1.2 + 14.0).clamp(0.0, 255.0) as u8);
        *pixel = Rgba([r, g, b, (a * fade) as u8]);
    }

    let accent = backdrop::accent(cover, true).unwrap_or(Rgb([214, 214, 224]));
    Scene {
        mist,
        cloud,
        glow,
        accent,
    }
}

/// The colour along the top of the cover screen after `time` seconds, for the title bar. Works out
/// what the interface draws there from the mist, which has to be as wide as it is high.
pub fn top(mist: &[u8], (width, height): (f32, f32), time: f32) -> Rgb {
    const POINTS: usize = 24;
    let side = MIST as usize;
    if mist.len() < side * side * 3 {
        return Rgb::default();
    }
    // Speeds are in degrees a second.
    let angle = |degrees: f32| (time * degrees).to_radians();
    let reach = width.hypot(height);
    // Each layer's middle, width and rotation.
    let layers = [
        (
            (0.5 + 0.05 * angle(7.0).sin(), 0.5 + 0.05 * angle(5.0).cos()),
            1.14,
            angle(1.7),
        ),
        (
            (
                0.24 + 0.17 * angle(9.0).sin(),
                0.28 + 0.2 * angle(11.0).cos(),
            ),
            0.78,
            angle(-2.6),
        ),
        (
            (
                0.8 + 0.15 * angle(8.0).cos(),
                0.76 + 0.2 * angle(10.0).sin(),
            ),
            0.7,
            angle(3.1) + 140f32.to_radians(),
        ),
    ];
    let mut sum = [0.0f32; 3];
    for point in 0..POINTS {
        let x = (point as f32 + 0.5) / POINTS as f32 * width;
        let mut colour = [0.0f32; 3];
        for (i, &((left, top), size, turned)) in layers.iter().enumerate() {
            let size = size * reach;
            let (dx, dy) = (x - left * width, -top * height);
            let (sin, cos) = turned.sin_cos();
            // Turned back, to find the spot in the picture.
            let (u, v) = (dx * cos + dy * sin, dy * cos - dx * sin);
            let (u, v) = (u / size + 0.5, v / size + 0.5);
            if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                continue;
            }
            let (column, row) = ((u * side as f32) as usize, (v * side as f32) as usize);
            // The clouds are the mist turned over, fading out to their edges.
            let (column, share) = if i == 0 {
                (column, 1.0)
            } else {
                let away = (u - 0.5).hypot(v - 0.5) * 2.0;
                let opacity = if i == 1 { 0.85 } else { 0.8 };
                (side - 1 - column, smooth(1.0 - away) * opacity)
            };
            let pixel = &mist[(row * side + column) * 3..][..3];
            for c in 0..3 {
                colour[c] += (pixel[c] as f32 - colour[c]) * share;
            }
        }
        // It gets darker towards the corners.
        let away = (x - width / 2.0).hypot(height / 2.0) / (reach / 2.0);
        let shade = if away < 0.55 {
            0.11 * away / 0.55
        } else {
            0.11 + 0.33 * (away - 0.55) / 0.45
        };
        for c in 0..3 {
            sum[c] += colour[c] * (1.0 - shade);
        }
    }
    Rgb(sum.map(|c| (c / POINTS as f32).round() as u8))
}

/// Fine grain to lay over everything, which hides the bands that large soft gradients show.
pub fn grain() -> RgbaImage {
    let mut noise = Noise::default();
    RgbaImage::from_fn(GRAIN, GRAIN, |_, _| {
        let shade = noise.next();
        let light = if shade > 0.0 { 255 } else { 0 };
        Rgba([light, light, light, (shade.abs() * 13.0) as u8])
    })
}

/// Rich but dark enough for white text, however pale the cover is.
fn deepen(pixel: [f32; 3]) -> [f32; 3] {
    let mut vivid = saturate(pixel, 1.75);
    // Dark yellow looks like mud, so it turns towards orange.
    let [r, g, b] = vivid;
    let yellow = (r.min(g) - b).max(0.0) * (1.0 - (g - r).max(0.0) / 30.0).max(0.0);
    vivid[1] -= yellow * 0.38;
    let grey = light(vivid).max(1.0);
    // Dark covers are lifted a little, bright ones come down a lot.
    let target = 8.0 + 150.0 * grey / (grey + 85.0);
    vivid.map(|c| c * target / grey.max(12.0))
}

fn saturate(pixel: [f32; 3], by: f32) -> [f32; 3] {
    let grey = light(pixel);
    pixel.map(|c| (grey + (c - grey) * by).clamp(0.0, 255.0))
}

fn light([r, g, b]: [f32; 3]) -> f32 {
    0.299 * r + 0.587 * g + 0.114 * b
}

fn smooth(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Steady noise from -0.5 to 0.5.
struct Noise(u32);

impl Default for Noise {
    fn default() -> Self {
        Self(0x2545_f491)
    }
}

impl Noise {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 & 0xffff) as f32 / 65535.0 - 0.5
    }
}

/// How sound levels look as a wave, as the outline of a shape 1000 wide and 100 high that stands
/// on its lower edge. Deep notes are in the middle. `time` makes it sway, `lift` from 0 to 1 is
/// how high it may get.
pub fn wave(levels: &[f32], time: f32, lift: f32, out: &mut String) {
    use std::fmt::Write;
    const POINTS: usize = 49;
    let last = levels.len().saturating_sub(1).max(1) as f32;
    let height = |point: usize| {
        let across = point as f32 / (POINTS - 1) as f32 * 2.0 - 1.0;
        // The highest notes are mostly silence, so they don't get a share of the width.
        let band = across.abs().powf(0.85) * last * 0.9;
        let (low, part) = (band as usize, band.fract());
        let get = |i: usize| levels.get(i).copied().unwrap_or(0.0);
        // Averaged with its neighbours for a softer line.
        let level = |i: usize| {
            let wide = get(i.saturating_sub(2)) + get(i + 2);
            (wide + 2.0 * (get(i.saturating_sub(1)) + get(i + 1)) + 3.0 * get(i)) / 9.0
        };
        let level = level(low) * (1.0 - part) + level(low + 1) * part;
        let sway = 0.5 + 0.5 * (across * 5.0 + time * 0.7).sin();
        let drift = 0.5 + 0.5 * (across * 2.3 - time * TAU / 17.0).sin();
        let edge = smooth((1.0 - across.abs()) * 3.0);
        let still = 3.0 + 4.0 * drift;
        100.0 - (still + level * (62.0 + 30.0 * sway)) * lift * (0.25 + 0.75 * edge)
    };
    let x = |point: usize| point as f32 * 1000.0 / (POINTS - 1) as f32;
    out.clear();
    let mut before = (0.0, height(0));
    let _ = write!(out, "M-9 112 L-9 {:.1} L0 {:.1}", before.1, before.1);
    for point in 1..POINTS {
        let here = (x(point), height(point));
        let middle = ((before.0 + here.0) / 2.0, (before.1 + here.1) / 2.0);
        let _ = write!(
            out,
            " Q{:.1} {:.1} {:.1} {:.1}",
            before.0, before.1, middle.0, middle.1
        );
        before = here;
    }
    let _ = write!(out, " L1009 {:.1} L1009 112 Z", before.1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_the_colour_along_the_top() {
        let side = MIST as usize;
        let plain = [200, 100, 50].repeat(side * side);
        for time in [0.0, 13.0, 500.0] {
            let Rgb([r, g, b]) = top(&plain, (1240.0, 780.0), time);
            assert!((140..200).contains(&r), "{r}");
            assert!(r.abs_diff(g * 2) <= 2 && g.abs_diff(b * 2) <= 2);
        }
        // Red above blue, and hardly turned yet.
        let halves: Vec<u8> = (0..side * side)
            .flat_map(|i| {
                if i / side < side / 2 {
                    [200, 0, 0]
                } else {
                    [0, 0, 200]
                }
            })
            .collect();
        let Rgb([r, _, b]) = top(&halves, (1240.0, 780.0), 0.0);
        assert!(r > b * 2, "{r} {b}");
    }

    #[test]
    fn stays_dark_enough_and_fades_out() {
        for colour in [[255; 3], [0; 3], [255, 240, 20], [20, 20, 90]] {
            let scene = scene(&RgbImage::from_pixel(300, 300, image::Rgb(colour)));
            for pixel in scene.mist.pixels() {
                assert!(light(pixel.0.map(f32::from)) < 126.0, "{colour:?}");
            }
            assert!(scene.cloud.get_pixel(0, 0).0[3] <= 1);
            assert_eq!(scene.glow.get_pixel(0, 48).0[3], 0);
            assert!(scene.glow.get_pixel(48, 48).0[3] > 230);
        }
        assert!(scene(&RgbImage::new(1, 1)).mist.width() > 1);
    }

    #[test]
    fn draws_a_closed_wave_inside_its_box() {
        let mut path = String::new();
        for levels in [vec![], vec![0.0; 32], vec![1.0; 32]] {
            wave(&levels, 3.0, 1.0, &mut path);
            assert!(path.starts_with("M-9 112") && path.ends_with('Z'));
            let numbers = path.split([' ', 'M', 'L', 'Q', 'Z']);
            let numbers: Vec<f32> = numbers.filter_map(|n| n.parse().ok()).collect();
            assert!(numbers.iter().all(|n| (-9.0..=1009.0).contains(n)));
        }
    }
}

//! Paints the window background: the theme's gradient with a blurred cover or picture over it.

use image::imageops::{self, FilterType};
use image::RgbImage;

use crate::theme::{Look, Rgb, Theme};

/// Blurred, this is plenty, and the graphics card scales it up smoothly.
const SMALL: (u32, u32) = (320, 200);
/// Used when a picture is shown nearly sharp.
const LARGE: (u32, u32) = (1600, 1000);

pub fn paint(theme: &Theme, look: &Look, picture: Option<&RgbImage>) -> RgbImage {
    let sharp = picture.is_some_and(|p| p.width() > 700) && look.background_blur < 0.25;
    let (width, height) = if sharp { LARGE } else { SMALL };

    let layer = picture.map(|picture| {
        // Blurring a small copy looks the same and costs next to nothing.
        let filled = fill(picture, width, height);
        let radius = look.background_blur * width as f32 * 0.14;
        if radius < 0.5 {
            filled
        } else {
            imageops::fast_blur(&filled, radius)
        }
    });

    let brightness = 0.35 + look.brightness * 1.3;
    let contrast = 0.4 + look.contrast * 1.2;
    let saturation = look.saturation * 2.0;
    let dark = theme.text.luminance() > 0.5;
    let mut noise = 0x2545_f491_u32;

    RgbImage::from_fn(width, height, |x, y| {
        let across = x as f32 / width as f32;
        let down = y as f32 / height as f32;
        let base = theme.gradient(across * 0.45 + down * 0.55).0;
        let mut pixel: [f32; 3] = std::array::from_fn(|i| base[i] as f32);
        if let Some(layer) = &layer {
            let over = layer.get_pixel(x, y).0;
            for i in 0..3 {
                pixel[i] += (over[i] as f32 - pixel[i]) * look.strength;
            }
        }

        let grey = 0.299 * pixel[0] + 0.587 * pixel[1] + 0.114 * pixel[2];
        // A random half step per pixel hides the bands smooth gradients would show.
        noise ^= noise << 13;
        noise ^= noise >> 17;
        noise ^= noise << 5;
        let dither = (noise & 0xff) as f32 / 255.0 - 0.5;
        let pixel = pixel.map(|c| {
            let c = grey + (c - grey) * saturation;
            ((c - 90.0) * contrast + 90.0).clamp(0.0, 255.0)
        });
        let pixel = keep_readable(pixel, dark);
        image::Rgb(pixel.map(|c| (c * brightness + dither).round().clamp(0.0, 255.0) as u8))
    })
}

/// Eases bright spots down for light text, and dark spots up for dark text, so a pale cover
/// can't drown out what is written over it.
fn keep_readable(pixel: [f32; 3], dark: bool) -> [f32; 3] {
    const KNEE: f32 = 58.0;
    const ROOM: f32 = 52.0;
    let grey = 0.299 * pixel[0] + 0.587 * pixel[1] + 0.114 * pixel[2];
    if dark {
        if grey <= KNEE {
            return pixel;
        }
        // Approaches KNEE + ROOM however bright the pixel is.
        let over = grey - KNEE;
        let target = KNEE + ROOM * over / (over + ROOM);
        pixel.map(|c| c * target / grey)
    } else {
        let under = (200.0 - grey).max(0.0);
        let lift = under * under / (under + 30.0);
        pixel.map(|c| c + (255.0 - c) * lift / (255.0 - grey).max(1.0))
    }
}

/// Scales and crops to cover the whole area.
fn fill(picture: &RgbImage, width: u32, height: u32) -> RgbImage {
    let (from_width, from_height) = (picture.width() as f32, picture.height() as f32);
    let scale = (width as f32 / from_width).max(height as f32 / from_height);
    let crop_width = (width as f32 / scale).min(from_width) as u32;
    let crop_height = (height as f32 / scale).min(from_height) as u32;
    let left = (picture.width() - crop_width) / 2;
    let top = (picture.height() - crop_height) / 2;
    let crop = imageops::crop_imm(picture, left, top, crop_width.max(1), crop_height.max(1));
    imageops::resize(&crop.to_image(), width, height, FilterType::Triangle)
}

/// The average colour of the whole background.
pub fn average(backdrop: &RgbImage) -> Rgb {
    let mut sum = [0u64; 3];
    for pixel in backdrop.pixels() {
        for i in 0..3 {
            sum[i] += pixel.0[i] as u64;
        }
    }
    let pixels = (backdrop.width() as u64 * backdrop.height() as u64).max(1);
    Rgb(sum.map(|c| (c / pixels) as u8))
}

/// The average colour along the top, for the title bar to blend into.
pub fn top_edge(backdrop: &RgbImage) -> Rgb {
    let mut sum = [0u64; 3];
    for x in 0..backdrop.width() {
        let pixel = backdrop.get_pixel(x, 0).0;
        for i in 0..3 {
            sum[i] += pixel[i] as u64;
        }
    }
    Rgb(sum.map(|c| (c / backdrop.width().max(1) as u64) as u8))
}

/// The most striking colour of a cover, adjusted to work as an accent. `None` for grey covers.
pub fn accent(cover: &RgbImage, dark: bool) -> Option<Rgb> {
    const HUES: usize = 24;
    let small = imageops::resize(cover, 40, 40, FilterType::Triangle);
    let mut weights = [0.0f32; HUES];
    let mut angles = [0.0f32; HUES];
    for pixel in small.pixels() {
        let (hue, saturation, lightness) = to_hsl(pixel.0);
        // Vivid mid-tones count, near-black, near-white and grey don't.
        let weight = saturation.powi(2) * (1.0 - (lightness * 2.0 - 1.0).abs());
        let bin = ((hue / 360.0 * HUES as f32) as usize).min(HUES - 1);
        weights[bin] += weight;
        angles[bin] += weight * hue;
    }
    let best = (0..HUES).max_by(|&a, &b| weights[a].total_cmp(&weights[b]))?;
    if weights[best] < 6.0 {
        return None;
    }
    let hue = angles[best] / weights[best];
    Some(from_hsl(hue, 0.85, if dark { 0.76 } else { 0.42 }))
}

fn to_hsl(rgb: [u8; 3]) -> (f32, f32, f32) {
    let [r, g, b] = rgb.map(|c| c as f32 / 255.0);
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let (lightness, range) = ((max + min) / 2.0, max - min);
    if range < 1e-4 {
        return (0.0, 0.0, lightness);
    }
    let saturation = range / (1.0 - (2.0 * lightness - 1.0).abs()).max(1e-4);
    let sector = if max == r {
        ((g - b) / range).rem_euclid(6.0)
    } else if max == g {
        (b - r) / range + 2.0
    } else {
        (r - g) / range + 4.0
    };
    (sector * 60.0, saturation.min(1.0), lightness)
}

pub fn from_hsl(hue: f32, saturation: f32, lightness: f32) -> Rgb {
    let spread = saturation * lightness.min(1.0 - lightness);
    Rgb([0.0, 8.0, 4.0].map(|offset| {
        let k = (offset + hue / 30.0).rem_euclid(12.0);
        let c = lightness - spread * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0);
        (c * 255.0).round() as u8
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::built_in;

    #[test]
    fn hsl_round_trip() {
        for rgb in [[255, 0, 0], [12, 200, 90], [40, 60, 220], [128, 128, 128]] {
            let (h, s, l) = to_hsl(rgb);
            let back = from_hsl(h, s, l).0;
            for i in 0..3 {
                assert!(back[i].abs_diff(rgb[i]) <= 2, "{rgb:?} became {back:?}");
            }
        }
    }

    #[test]
    fn finds_accents() {
        let red = RgbImage::from_fn(50, 50, |x, _| {
            image::Rgb(if x < 20 { [210, 30, 40] } else { [20, 20, 22] })
        });
        let [r, g, b] = accent(&red, true).unwrap().0;
        assert!(r > g && r > b);
        assert_eq!(
            accent(&RgbImage::from_pixel(9, 9, image::Rgb([90; 3])), true),
            None
        );
    }

    #[test]
    fn text_stays_readable_over_any_cover() {
        for (name, theme) in built_in() {
            let dark = theme.text.luminance() > 0.5;
            let worst = if dark { 255 } else { 0 };
            let cover = RgbImage::from_pixel(64, 64, image::Rgb([worst; 3]));
            let painted = top_edge(&paint(&theme, &theme.look, Some(&cover))).luminance();
            let gap = (theme.text.luminance() - painted).abs();
            assert!(gap > 0.45, "{name}: only {gap} apart");
        }
    }

    #[test]
    fn paints_any_picture_shape() {
        let (_, theme) = &built_in()[0];
        for size in [(1, 1), (3, 900), (900, 3), (2000, 1200)] {
            let picture = RgbImage::from_pixel(size.0, size.1, image::Rgb([200, 40, 90]));
            for blur in [0.0, 1.0] {
                let look = Look {
                    background_blur: blur,
                    ..theme.look
                };
                assert!(paint(theme, &look, Some(&picture)).width() >= SMALL.0);
            }
        }
        assert_eq!(paint(theme, &theme.look, None).dimensions(), SMALL);
    }
}

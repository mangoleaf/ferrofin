//! BlurHash encoding in one pass over the pixels.
//!
//! The `blurhash` crate's `encode` (0.2.3) computes each of the up to 81
//! components in a pass of its own over every pixel, and each pass is one chain
//! of dependent additions per channel, so it runs at the latency of a float
//! addition, not its throughput: about a seventh of a library scan's CPU went
//! there. This encoder reads each pixel once and adds it to every component's
//! sums at once. Each component still sums exactly the same products in the
//! same order, so every sum, and so every hash, is the crate's bit for bit
//! (`the_crate_and_this_encoder_agree`); the components are independent of one
//! another, which is what lets the CPU overlap them.
//!
//! The tables are the crate's, built by its build script with these formulas.

use std::f32::consts::PI;
use std::sync::LazyLock;

/// `blurhash`'s `LINEAR_TO_SRGB_LOOKUP_SIZE` (its default
/// `fast-linear-to-srgb` feature).
const LINEAR_TO_SRGB_SIZE: usize = 8192;

/// The base 83 digits, in order.
const BASE83: &[u8; 83] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz#$%*+,-.:;=?@[]^_{|}~";

/// An sRGB byte as linear light, 0.0 to 1.0 (`SRGB_LOOKUP`).
static SRGB_TO_LINEAR: LazyLock<[f32; 256]> = LazyLock::new(|| {
    std::array::from_fn(|value| {
        let v = f32::from(u8::try_from(value).unwrap_or(u8::MAX)) / 255.;
        if v <= 0.04045 {
            v / 12.92
        } else {
            f32::powf((v + 0.055) / 1.055, 2.4)
        }
    })
});

/// Linear light as an sRGB byte, over [`LINEAR_TO_SRGB_SIZE`] steps
/// (`LINEAR_TO_SRGB_LOOKUP`).
static LINEAR_TO_SRGB: LazyLock<Vec<u8>> = LazyLock::new(|| {
    #[allow(clippy::cast_precision_loss)] // 8,191 is exact in an f32
    let last = (LINEAR_TO_SRGB_SIZE - 1) as f32;
    (0..LINEAR_TO_SRGB_SIZE)
        .map(|i| {
            #[allow(clippy::cast_precision_loss)]
            let v = (i as f32 / last).clamp(0., 1.);
            let rounded = if v <= 0.003_130_8 {
                (v * 12.92 * 255. + 0.5).round()
            } else {
                ((1.055 * 255.) * f32::powf(v, 1. / 2.4) - (0.055 * 255. - 0.5)).round()
            };
            // In 0..=255 by construction, as the crate's `as u8`.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let byte = rounded as u8;
            byte
        })
        .collect()
});

/// Why a hash could not be made: the crate's `ComponentsOutOfRange`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ComponentsOutOfRange;

impl std::fmt::Display for ComponentsOutOfRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The crate's message.
        f.write_str("blurhash must have between 1 and 9 components")
    }
}

/// The BlurHash of the `width`×`height` RGBA image `rgba` with
/// `components_x`×`components_y` components, each 1 to 9: the `blurhash`
/// crate's `encode`.
///
/// # Panics
///
/// As the crate does, when `rgba` holds fewer than `width`×`height` pixels.
pub(crate) fn encode(
    components_x: u32,
    components_y: u32,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<String, ComponentsOutOfRange> {
    if !(1..=9).contains(&components_x) || !(1..=9).contains(&components_y) {
        return Err(ComponentsOutOfRange);
    }
    let factors = factors(components_x, components_y, width, height, rgba);
    let (dc, ac) = (factors[0], &factors[1..]);

    let mut hash = String::with_capacity(6 + 2 * ac.len());
    base83_into((components_x - 1) + (components_y - 1) * 9, 1, &mut hash);
    let maximum = if ac.is_empty() {
        base83_into(0, 1, &mut hash);
        1.
    } else {
        let actual = ac
            .iter()
            .flatten()
            .map(|v| v.abs())
            .reduce(f32::max)
            .unwrap_or(0.);
        // Clamped to 0..=82 first, as the crate's `as u32`.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let quantised = f32::floor(actual * 166. - 0.5).clamp(0., 82.) as u32;
        base83_into(quantised, 1, &mut hash);
        #[allow(clippy::cast_precision_loss)] // at most 83
        let maximum = (quantised + 1) as f32 / 166.;
        maximum
    };
    let srgb = |v: f32| u32::from(linear_to_srgb(v));
    base83_into(
        (srgb(dc[0]) << 16) + (srgb(dc[1]) << 8) + srgb(dc[2]),
        4,
        &mut hash,
    );
    for value in ac {
        let quant = |v: f32| {
            // Clamped to 0..=18, as the crate's `as i32` then min/max.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let q = (f32::floor(sign_pow(v / maximum, 0.5) * 9. + 9.5) as i32).clamp(0, 18) as u32;
            q
        };
        base83_into(
            quant(value[0]) * 19 * 19 + quant(value[1]) * 19 + quant(value[2]),
            2,
            &mut hash,
        );
    }
    Ok(hash)
}

/// The crate's `multiply_basis_function` for every component, `[r, g, b]` in
/// its order (`y` outer, `x` inner), in one pass over the pixels.
///
/// For each component the crate adds `cos_x[x] * cos_y[y] * linear` for every
/// pixel, rows top to bottom and each row left to right, into one sum per
/// channel. Here every pixel is added to all the components' sums in turn, in
/// the same pixel order, with the same products: the per-component tables
/// hold the very cosines the crate computes.
fn factors(
    components_x: u32,
    components_y: u32,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Vec<[f32; 3]> {
    let per_row = components_x as usize;
    let count = per_row * components_y as usize;
    // Rounded up to whole vectors: the padding lanes' bases are 0, and their
    // sums are never read.
    let lanes = count.next_multiple_of(8);
    let (columns, rows) = (width as usize, height as usize);
    let srgb = &*SRGB_TO_LINEAR;

    // `cos_pi_cx_over_width[x]` of every component, laid out per pixel column:
    // `basis_x[column * lanes + k]` for component `k = cy * components_x + cx`.
    let cosines = |components: u32, size: u32| -> Vec<Vec<f32>> {
        (0..components)
            .map(|c| {
                #[allow(clippy::cast_precision_loss)] // at most 9 and 2^24
                let step = PI * c as f32 / size as f32;
                #[allow(clippy::cast_precision_loss)]
                (0..size).map(|i| f32::cos(step * i as f32)).collect()
            })
            .collect()
    };
    let cos_x = cosines(components_x, width);
    let cos_y = cosines(components_y, height);
    let mut basis_x = vec![0.; columns * lanes];
    for (column, bases) in basis_x.chunks_exact_mut(lanes).enumerate() {
        for (component, basis) in bases.iter_mut().enumerate().take(count) {
            *basis = cos_x[component % per_row][column];
        }
    }

    let mut red = vec![0_f32; lanes];
    let mut green = vec![0_f32; lanes];
    let mut blue = vec![0_f32; lanes];
    let mut basis_y = vec![0_f32; lanes];
    let mut basis = vec![0_f32; lanes];
    // `max(1)`: an empty image has no rows to read, as in the crate, where
    // `chunks_exact(0)` would panic.
    for (row, pixels) in rgba.chunks_exact(columns.max(1) * 4).take(rows).enumerate() {
        for (component, slot) in basis_y.iter_mut().enumerate().take(count) {
            *slot = cos_y[component / per_row][row];
        }
        for (pixel, bases_x) in pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(basis_x.chunks_exact(lanes))
        {
            let linear = [
                srgb[usize::from(pixel[0])],
                srgb[usize::from(pixel[1])],
                srgb[usize::from(pixel[2])],
            ];
            for ((slot, cos_x), cos_y) in basis.iter_mut().zip(bases_x).zip(&basis_y) {
                *slot = cos_x * cos_y;
            }
            for (sum, basis) in red.iter_mut().zip(&basis) {
                *sum += basis * linear[0];
            }
            for (sum, basis) in green.iter_mut().zip(&basis) {
                *sum += basis * linear[1];
            }
            for (sum, basis) in blue.iter_mut().zip(&basis) {
                *sum += basis * linear[2];
            }
        }
    }

    #[allow(clippy::cast_precision_loss)] // the crate's `(width * height) as f32`
    let pixels = width.wrapping_mul(height) as f32;
    (0..count)
        .map(|k| {
            let normalisation = if k == 0 { 1. } else { 2. };
            let scale = normalisation / pixels;
            [red[k] * scale, green[k] * scale, blue[k] * scale]
        })
        .collect()
}

/// The crate's `linear_to_srgb`, through its lookup table.
fn linear_to_srgb(value: f32) -> u8 {
    let v = value.clamp(0., 1.);
    // Non-negative and at most the table's size.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let index = ((LINEAR_TO_SRGB_SIZE as f32 * v) as usize).min(LINEAR_TO_SRGB_SIZE - 1);
    LINEAR_TO_SRGB[index]
}

/// The crate's `sign_pow`.
fn sign_pow(value: f32, exponent: f32) -> f32 {
    f32::copysign(f32::powf(value.abs(), exponent), value)
}

/// Appends `value` as `length` base 83 digits, most significant first.
fn base83_into(value: u32, length: u32, hash: &mut String) {
    for i in 1..=length {
        let digit = (value / 83_u32.pow(length - i)) % 83;
        hash.push(char::from(BASE83[digit as usize]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic test image: smooth gradients, a hard edge and noise, so
    /// every component carries something.
    fn image(width: u32, height: u32, seed: u32) -> Vec<u8> {
        let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        let mut noise = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut out = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let edge = if x * 3 > width { 160 } else { 0 };
                let n = noise();
                #[allow(clippy::cast_possible_truncation)]
                out.extend_from_slice(&[
                    ((x * 255 / width.max(1)) as u8).wrapping_add(edge),
                    ((y * 255 / height.max(1)) as u8) ^ (n as u8 & 0x1f),
                    (n >> 8) as u8,
                    255,
                ]);
            }
        }
        out
    }

    /// Bit for bit the `blurhash` crate's hash: every component count, image
    /// shapes from none and a pixel to the 128-pixel fit the server hashes,
    /// solid, black, white and noisy images.
    #[test]
    fn the_crate_and_this_encoder_agree() {
        let shapes = [
            (1, 1),
            (2, 3),
            (16, 16),
            (85, 128),
            (128, 72),
            (128, 128),
            (7, 128),
            (0, 5),
            (5, 0),
        ];
        let mut checked = 0;
        for (seed, (w, h)) in shapes.into_iter().enumerate() {
            let images = [
                image(w, h, u32::try_from(seed).unwrap_or(0)),
                vec![0; (w * h * 4) as usize],
                vec![255; (w * h * 4) as usize],
                [12, 200, 90, 255].repeat((w * h) as usize),
            ];
            for rgba in &images {
                for cx in 1..=9 {
                    for cy in 1..=9 {
                        assert_eq!(
                            encode(cx, cy, w, h, rgba),
                            Ok(blurhash::encode(cx, cy, w, h, rgba).expect("crate")),
                            "{w}x{h}, {cx}x{cy} components"
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 9 * 4 * 81);
    }

    #[test]
    fn components_out_of_range_are_refused_as_the_crate_does() {
        let rgba = image(4, 4, 1);
        for (cx, cy) in [(0, 1), (1, 0), (10, 3), (3, 10)] {
            assert_eq!(encode(cx, cy, 4, 4, &rgba), Err(ComponentsOutOfRange));
            assert!(blurhash::encode(cx, cy, 4, 4, &rgba).is_err());
        }
        assert_eq!(
            ComponentsOutOfRange.to_string(),
            blurhash::encode(0, 1, 4, 4, &rgba)
                .expect_err("refused")
                .to_string()
        );
    }

    /// Times both encoders on a poster's fit (85×128, 4×5 components). Run by
    /// hand: `cargo test -p ferrofin-drawing --release blur_hash_speed -- --ignored --nocapture`.
    #[test]
    #[ignore = "a timing, run by hand"]
    fn blur_hash_speed() {
        let rgba = image(85, 128, 9);
        let time = |f: &dyn Fn() -> String| {
            let start = std::time::Instant::now();
            for _ in 0..200 {
                std::hint::black_box(f());
            }
            start.elapsed() / 200
        };
        let crate_time = time(&|| blurhash::encode(4, 5, 85, 128, &rgba).expect("crate"));
        let ours = time(&|| encode(4, 5, 85, 128, &rgba).expect("ours"));
        println!("crate {crate_time:?}, one pass {ours:?} per hash");
    }
}

//! Build-time lookup tables of the BlurHash encoder (`src/blur_hash.rs`).
//!
//! The `blurhash` crate (0.2.3, MIT OR Apache-2.0, copyright 2019 Raincal)
//! generates its sRGB tables in its build script, and these are the same
//! formulas, written out with `{:?}` as it writes them. Generated here, the
//! tables come from the build host's `powf`, as the crate's did, and not from
//! whatever libm the server later runs on: a release cross-built for another
//! target hashes exactly as before.

/// The crate's `LINEAR_TO_SRGB_LOOKUP_SIZE` (its default `fast-linear-to-srgb`
/// feature).
const LINEAR_TO_SRGB_SIZE: usize = 8192;

/// The crate's build-script `linear_to_srgb`.
fn linear_to_srgb(value: f32) -> u8 {
    let v = value.clamp(0., 1.);
    // The crate's saturating `as u8`: 1.0 gives 255.5, rounded to 256, read as 255.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let byte = if v <= 0.003_130_8 {
        (v * 12.92 * 255. + 0.5).round() as u8
    } else {
        ((1.055 * 255.) * f32::powf(v, 1. / 2.4) - (0.055 * 255. - 0.5)).round() as u8
    };
    byte
}

/// The crate's build-script `srgb_to_linear`.
fn srgb_to_linear(value: u8) -> f32 {
    let v = f32::from(value) / 255.;
    if v <= 0.04045 {
        v / 12.92
    } else {
        f32::powf((v + 0.055) / 1.055, 2.4)
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let srgb_table: Vec<f32> = (0..=u8::MAX).map(srgb_to_linear).collect();
    #[allow(clippy::cast_precision_loss)] // at most 8,191, exact in an f32
    let linear_table: Vec<u8> = (0..LINEAR_TO_SRGB_SIZE)
        .map(|i| linear_to_srgb(i as f32 / (LINEAR_TO_SRGB_SIZE - 1) as f32))
        .collect();
    let tables = format!(
        "/// An sRGB byte as linear light, 0.0 to 1.0 (the crate's `SRGB_LOOKUP`).\n\
         pub(super) static SRGB_TO_LINEAR: [f32; 256] = {srgb_table:?};\n\
         /// Linear light as an sRGB byte, over {LINEAR_TO_SRGB_SIZE} steps (the crate's\n\
         /// `LINEAR_TO_SRGB_LOOKUP`).\n\
         pub(super) static LINEAR_TO_SRGB: [u8; {LINEAR_TO_SRGB_SIZE}] = {linear_table:?};\n"
    );
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    std::fs::write(out.join("blur_hash_tables.rs"), tables).expect("write the BlurHash tables");
}

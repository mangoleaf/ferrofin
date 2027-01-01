//! Image processing for Ferrofin — port of `Jellyfin.Drawing` + `Emby.Photos`.
//!
//! Implements the `ferrofin-traits` `ImageProcessor` / `ImageEncoder` traits via
//! the `image` crate (decoding every format but JPEG, crop, PNG),
//! `fast_image_resize`, libwebp for writing WebP and libjpeg-turbo, Skia's own
//! JPEG codec, for reading and writing JPEG; no native Skia.

mod badges;
mod blur_hash;
pub mod error;
pub mod image_encoder;
pub mod limits;
pub mod null_encoder;
pub mod photo_provider;
pub mod processor;
mod scaled_jpeg;
mod splashscreen;

pub use error::DrawingError;
pub use image_encoder::ImageCrateEncoder;
pub use limits::ImageLimits;
pub use null_encoder::NullImageEncoder;
pub use photo_provider::{PhotoItem, PhotoProvider, is_exif_candidate};
pub use processor::{FileMeta, ImageProcessor, StdFileMeta};

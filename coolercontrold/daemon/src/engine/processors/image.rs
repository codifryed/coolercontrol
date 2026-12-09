// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use sha2::Digest;
use std::ops::Not;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::api::CCError;
use crate::cc_fs;
use crate::device::LcdInfo;
use crate::paths;
use anyhow::{anyhow, bail, Result};
use log::{debug, info, warn};
use mime::Mime;
use sha2::Sha256;

pub use cc_image::supported_image_types;

/// `cc_image::process_image` is synchronous and CPU-bound (decode, resize, re-encode, plus gifski's
/// worker threads for GIFs). Running it via `crate::rt::spawn_blocking` keeps it off the async
/// runtime, so `cc_image` itself stays runtime-agnostic.
///
/// A file that cannot be processed is the uploader's mistake: undecodable or past a limit.
pub async fn process_image(
    content_type: Mime,
    file_data: Vec<u8>,
    screen_width: u32,
    screen_height: u32,
) -> Result<(Mime, Vec<u8>)> {
    crate::rt::spawn_blocking(move || {
        cc_image::process_image(&content_type, file_data, screen_width, screen_height)
    })
    .await
    .map_err(|err| anyhow!("Image processing task failed: {err}"))?
    .map_err(|err| {
        CCError::UserError {
            msg: format!("Image cannot be processed: {err:#}"),
        }
        .into()
    })
}

const SUPPORTED_IMAGE_FORMATS: [&str; 6] = ["jpg", "jpeg", "png", "gif", "tiff", "bmp"];
// This limits files we try to process to sizes possible to be acceptable to the LCD screen.
const MAX_SCANNABLE_IMAGE_FILE_SIZE_BYTES: u64 = 50_000_000;
const MAX_CAROUSEL_ITEMS: usize = 50;
const CAROUSEL_IMAGE_DIRECTORY: &str = "carousel";

/// The scan runs on the blocking pool: the directory is the user's, maybe on a network or
/// removable mount, and up to `MAX_CAROUSEL_ITEMS` images of up to 50 MB are each hashed with
/// SHA-256 and processed.
pub async fn process_carousel_images(
    images_path_str: &str,
    lcd_info: LcdInfo,
) -> Result<Vec<String>> {
    let images_path_str = images_path_str.to_owned();
    crate::rt::spawn_blocking(move || process_carousel_images_blocking(&images_path_str, &lcd_info))
        .await
        .map_err(|err| anyhow!("Carousel image processing failed: {err}"))?
}

fn process_carousel_images_blocking(
    images_path_str: &str,
    lcd_info: &LcdInfo,
) -> Result<Vec<String>> {
    let images_path = verify_images_path(images_path_str)?;
    let verified_image_paths = verify_images(&images_path)?;
    debug_assert!(verified_image_paths.len() <= MAX_CAROUSEL_ITEMS);
    create_carousel_processed_image_directory()?;
    let mut processed_image_paths = Vec::with_capacity(verified_image_paths.len());
    for path in verified_image_paths {
        // Read once: the hash names the processed file, and the bytes are processed if it is new.
        let file_data = std::fs::read(&path)?;
        let image_hash = image_digest(&file_data);
        // The content type is just used to know if it's processing an animated gif or a
        // static file, all processed static file output is encoded to png regardless of input.
        // A screen that cannot animate still shows the gif's first frame, which is what
        // the static path encodes. Skipping the file would empty a carousel of gifs instead.
        let content_type = if path.extension() == Some("gif".as_ref()) && lcd_info.gif_supported {
            mime::IMAGE_GIF
        } else {
            mime::IMAGE_PNG
        };
        let processed_image_path = create_carousel_lcd_image_path(&content_type, image_hash);
        debug!("New Image Path created: {}", processed_image_path.display());
        if processed_image_path.exists().not() {
            let too_large_marker_path = too_large_marker_path(&processed_image_path, lcd_info);
            if too_large_marker_path.exists() {
                debug!(
                    "Skipping Image file {}, known too large for LCD",
                    path.display()
                );
                continue;
            }
            let Some((_, processed_image_data)) = skip_on_panic(|| {
                cc_image::process_image(
                    &content_type,
                    file_data,
                    lcd_info.screen_width,
                    lcd_info.screen_height,
                )
            }) else {
                debug!("Image processing failed for path: {}", path.display());
                continue;
            };
            // We cut the official number in half here as there are issues with images bigger than
            // this, particularly for the carousel as it applies new gif/images regularly.
            if processed_image_data.len() > lcd_info.max_image_size_bytes as usize / 2 {
                info!(
                    "Skipping Image file {}, as after processing still too large for LCD. \
                    Max Size: {}MBs",
                    path.display(),
                    lcd_info.max_image_size_bytes / 1_000_000 / 2
                );
                // Without a cache file every schedule would process it again only to skip it.
                std::fs::write(&too_large_marker_path, [])?;
                continue;
            }
            std::fs::write(&processed_image_path, processed_image_data)?;
        }
        let processed_image_path_str = processed_image_path
            .to_str()
            .map(ToString::to_string)
            .ok_or_else(|| CCError::InternalError {
                msg: "Path to str conversion".to_string(),
            })?;
        processed_image_paths.push(processed_image_path_str);
    }
    Ok(processed_image_paths)
}

/// One image's processing, with a failure or a decoder panic on a malformed file both a skip: the
/// whole scan runs in one blocking task, so a panic must not fail the rest of the Carousel.
fn skip_on_panic<T, E>(process: impl FnOnce() -> std::result::Result<T, E>) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(process)) {
        Ok(Ok(processed)) => Some(processed),
        Ok(Err(_)) | Err(_) => None,
    }
}

fn verify_images_path(images_path_str: &str) -> Result<PathBuf> {
    if images_path_str.is_empty() {
        bail!("Images Path String should not be empty for LCD Carousel Scheduling");
    }
    let images_path = Path::new(images_path_str).to_owned();
    if images_path.exists().not() {
        bail!("Images Path should exist for LCD Carousel Scheduling");
    }
    if images_path.is_dir().not() {
        bail!("Images Path should be a directory for LCD Carousel Scheduling");
    }
    Ok(images_path)
}

fn verify_images(images_path: &Path) -> Result<Vec<PathBuf>> {
    let verified_image_paths = cc_fs::read_dir(images_path)?
        .filter_map(|res_entry| {
            res_entry.map_or_else(
                |_| None,
                |entry| {
                    let path = entry.path();
                    let extension = path.extension()?.to_str()?;
                    if SUPPORTED_IMAGE_FORMATS.contains(&extension).not() {
                        debug!(
                            "Unsupported image format: {extension} at {}",
                            path.display()
                        );
                        return None;
                    }
                    let file_size_bytes = cc_fs::metadata(&path).map_or(0, |meta| meta.size());
                    if file_size_bytes > MAX_SCANNABLE_IMAGE_FILE_SIZE_BYTES {
                        info!("Image size too large for LCD (>50MB) at {}", path.display());
                        return None;
                    }
                    if file_size_bytes == 0 {
                        debug!("Image size is empty {}", path.display());
                        return None;
                    }
                    debug!("Image verification complete for: {}", path.display());
                    Some(path)
                },
            )
        })
        .take(MAX_CAROUSEL_ITEMS)
        .collect::<Vec<PathBuf>>();
    if verified_image_paths.is_empty() {
        bail!("Images Path should contain at least 1 valid image for LCD Carousel Scheduling");
    }
    debug!("Completed image verification for all contained images");
    Ok(verified_image_paths)
}

fn create_carousel_processed_image_directory() -> Result<()> {
    let carousel_processed_image_dir = paths::config_dir().join(CAROUSEL_IMAGE_DIRECTORY);
    if carousel_processed_image_dir.exists().not() {
        std::fs::create_dir_all(&carousel_processed_image_dir)
            .inspect_err(|_| warn!("Error creating carousel processed image directory"))?;
    }
    Ok(())
}

fn create_carousel_lcd_image_path(content_type: &Mime, image_hash: String) -> PathBuf {
    if content_type == &mime::IMAGE_GIF {
        paths::config_dir()
            .join(CAROUSEL_IMAGE_DIRECTORY)
            .join(image_hash + ".gif")
    } else {
        paths::config_dir()
            .join(CAROUSEL_IMAGE_DIRECTORY)
            .join(image_hash + ".png")
    }
}

/// Named by the LCD parameters that decided the size, so another LCD or a changed limit retries.
fn too_large_marker_path(processed_image_path: &Path, lcd_info: &LcdInfo) -> PathBuf {
    let mut marker_path = processed_image_path.as_os_str().to_owned();
    marker_path.push(format!(
        ".{}x{}.{}.skip",
        lcd_info.screen_width, lcd_info.screen_height, lcd_info.max_image_size_bytes
    ));
    PathBuf::from(marker_path)
}

/// Names a processed image by its source's contents. Image files are bounded, so they are read
/// whole to hash.
fn image_digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    crate::hashutil::to_lower_hex(&hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_undecodable_image_is_a_user_error() {
        cc_fs::test_runtime(async {
            let err = process_image(mime::IMAGE_PNG, b"not an image".to_vec(), 64, 64)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err.downcast_ref::<CCError>(),
                    Some(CCError::UserError { .. })
                ),
                "{err:#}"
            );
        });
    }

    #[test]
    fn a_processed_image_is_named_by_the_sha256_of_its_source() {
        // The digest must keep the names earlier processed files were saved under, so none is
        // processed again. The FIPS 180-2 test vector for "abc".
        assert_eq!(
            image_digest(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    const PNG_1X1: [u8; 70] = [
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x64,
        0x60, 0xf8, 0x5f, 0x0f, 0x00, 0x02, 0x87, 0x01, 0x80, 0xeb, 0x47, 0xba, 0x92, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    fn lcd_info(max_image_size_bytes: u32) -> LcdInfo {
        LcdInfo {
            screen_width: 1,
            screen_height: 1,
            max_image_size_bytes,
            gif_supported: false,
        }
    }

    #[test]
    fn a_too_large_carousel_image_is_skipped_only_for_the_same_lcd() {
        let images_dir = tempfile::tempdir().unwrap();
        std::fs::write(images_dir.path().join("one.png"), PNG_1X1).unwrap();
        let images_path = images_dir.path().to_str().unwrap();
        let processed_image_path =
            create_carousel_lcd_image_path(&mime::IMAGE_PNG, image_digest(&PNG_1X1));
        let too_small_lcd = lcd_info(2);

        let too_small = process_carousel_images_blocking(images_path, &too_small_lcd).unwrap();
        assert!(too_small.is_empty());
        assert!(too_large_marker_path(&processed_image_path, &too_small_lcd).exists());

        // The image fits this LCD, so only its marker can make it skip.
        let marked_lcd = lcd_info(u32::MAX - 1);
        std::fs::write(
            too_large_marker_path(&processed_image_path, &marked_lcd),
            [],
        )
        .unwrap();
        let marked = process_carousel_images_blocking(images_path, &marked_lcd).unwrap();
        assert!(marked.is_empty());
        assert!(processed_image_path.exists().not());

        let large_enough =
            process_carousel_images_blocking(images_path, &lcd_info(u32::MAX)).unwrap();
        assert_eq!(large_enough.len(), 1);
        assert!(processed_image_path.exists());
    }

    #[test]
    fn a_panicking_or_failing_image_is_skipped() {
        assert_eq!(skip_on_panic(|| Ok::<_, ()>(7)), Some(7));
        assert_eq!(skip_on_panic(|| Err::<u8, _>("unsupported format")), None);
        assert_eq!(
            skip_on_panic(|| -> std::result::Result<u8, ()> { panic!("malformed image") }),
            None
        );
    }
}

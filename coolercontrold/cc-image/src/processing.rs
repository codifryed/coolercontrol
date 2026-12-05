// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::io::Cursor;
use std::str::FromStr;
use std::thread::JoinHandle;

use anyhow::{anyhow, Result};
use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, ImageDecoder, ImageReader, Limits};
use imgref::ImgVec;
use mime::Mime;

/// The widest or tallest image an upload may decode to. Screens are at most 640 pixels square,
/// so this leaves room for any photo or screen capture, but not for a header that claims a
/// canvas of gigabytes from a few bytes of file.
const MAX_SOURCE_DIMENSION: u32 = 8192;

/// The most a decoder may allocate for one upload.
const MAX_DECODE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;

/// The most frames a GIF may have. Each one is resized and re-encoded while the client waits.
const MAX_GIF_FRAMES: usize = 1000;

/// Browsers play a frame delay at or under this as [`DEFAULT_GIF_FRAME_DELAY_MS`], and GIFs made
/// for them rely on it. gifski also needs each frame after the first to come later.
const MIN_GIF_FRAME_DELAY_MS: f64 = 10.;
const DEFAULT_GIF_FRAME_DELAY_MS: f64 = 100.;

/// How long a frame shows, in seconds, as a browser would play it.
fn frame_delay_seconds(delay: image::Delay) -> f64 {
    let (numer, denom) = delay.numer_denom_ms();
    let delay_ms = f64::from(numer) / f64::from(denom);
    if delay_ms <= MIN_GIF_FRAME_DELAY_MS {
        DEFAULT_GIF_FRAME_DELAY_MS / 1_000.
    } else {
        delay_ms / 1_000.
    }
}

/// The most canvas pixels a GIF may decode in total. Every frame decodes to the full canvas, so
/// frames times canvas size is the work: 517 frames at 1920x1080, 16 at the 8192 square limit.
/// A GIF past this would not fit a screen's memory after processing anyway.
const MAX_GIF_DECODED_PIXELS: u64 = 1 << 30;

/// The most frames a GIF with this canvas may have.
fn max_gif_frames(width: u32, height: u32) -> usize {
    let canvas_pixels = u64::from(width) * u64::from(height);
    let within_budget = MAX_GIF_DECODED_PIXELS / canvas_pixels.max(1);
    usize::try_from(within_budget)
        .unwrap_or(usize::MAX)
        .min(MAX_GIF_FRAMES)
}

/// The most pixels `resize_to_fill` may scale an image to before it crops: what a decode may
/// allocate, at 4 bytes a pixel.
const MAX_FILL_PIXELS: u32 = 64 * 1024 * 1024;

/// Scales an image to cover the screen and crops the overflow, from the center.
///
/// `resize_to_fill` scales the whole image before it crops, so a thin image grows huge: 8192x1
/// covers a 640 square screen at 5,242,880x640, about 13 GB. Such an image is cropped to the
/// screen's aspect ratio first, which frames it the same but can sample a fraction of a pixel
/// apart. Every other image keeps `resize_to_fill`, and so its exact output.
fn fill_screen(
    image: &image::DynamicImage,
    screen_width: u32,
    screen_height: u32,
    filter: FilterType,
) -> Result<image::DynamicImage> {
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 || screen_width == 0 || screen_height == 0 {
        return Err(anyhow!(
            "cannot fill a {screen_width}x{screen_height} screen with a {width}x{height} image"
        ));
    }
    if fill_scales_within_limit(width, height, screen_width, screen_height) {
        return Ok(image.resize_to_fill(screen_width, screen_height, filter));
    }
    let (crop_x, crop_y, crop_width, crop_height) =
        fill_crop(width, height, screen_width, screen_height);
    Ok(image
        .crop_imm(crop_x, crop_y, crop_width, crop_height)
        .resize_exact(screen_width, screen_height, filter))
}

/// Whether covering the screen scales the whole image to at most [`MAX_FILL_PIXELS`].
fn fill_scales_within_limit(
    width: u32,
    height: u32,
    screen_width: u32,
    screen_height: u32,
) -> bool {
    let ratio = f64::max(
        f64::from(screen_width) / f64::from(width),
        f64::from(screen_height) / f64::from(height),
    );
    let scaled_pixels = (f64::from(width) * ratio).ceil() * (f64::from(height) * ratio).ceil();
    scaled_pixels <= f64::from(MAX_FILL_PIXELS)
}

/// The centered part of a `width` by `height` image with the screen's aspect ratio, as
/// `(x, y, width, height)`. All sizes are at least 1.
fn fill_crop(
    width: u32,
    height: u32,
    screen_width: u32,
    screen_height: u32,
) -> (u32, u32, u32, u32) {
    let (w, h) = (u64::from(width), u64::from(height));
    let (sw, sh) = (u64::from(screen_width), u64::from(screen_height));
    // Rounded to the nearest pixel, and never more than the image has.
    let narrow =
        |side: u64, num: u64, den: u64, limit: u64| ((side * num + den / 2) / den).clamp(1, limit);
    if w * sh > h * sw {
        let crop_width = narrow(h, sw, sh, w);
        let crop_width = u32::try_from(crop_width).expect("at most the image width");
        (width.saturating_sub(crop_width) / 2, 0, crop_width, height)
    } else {
        let crop_height = narrow(w, sh, sw, h);
        let crop_height = u32::try_from(crop_height).expect("at most the image height");
        (
            0,
            height.saturating_sub(crop_height) / 2,
            width,
            crop_height,
        )
    }
}

/// Bounds every decode of uploaded data, which `GifDecoder` otherwise leaves unlimited.
fn upload_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
    limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    limits
}

/// Returns the supported image MIME types for LCD screen uploads.
// MIME string literals are valid by construction; unwrap cannot fail.
#[allow(clippy::missing_panics_doc)]
#[must_use]
pub fn supported_image_types() -> [Mime; 5] {
    // Constant string literal, so parsing cannot fail.
    let image_tiff: Mime = Mime::from_str("image/tiff").unwrap();
    [
        mime::IMAGE_PNG,
        mime::IMAGE_GIF,
        mime::IMAGE_JPEG,
        mime::IMAGE_BMP,
        image_tiff,
    ]
}

/// Takes uploaded image data and processes it for the LCD/Screen.
/// Ensures images are properly sized, cropped, and standardized.
///
/// CPU-bound and blocking (GIFs use worker threads internally), and runtime-agnostic. Callers on an
/// async runtime should run it on a blocking thread so it does not stall the executor.
///
/// # Errors
///
/// Returns an error if decoding, resizing, or re-encoding fails.
pub fn process_image(
    content_type: &Mime,
    file_data: Vec<u8>,
    screen_width: u32,
    screen_height: u32,
) -> Result<(Mime, Vec<u8>)> {
    if *content_type == mime::IMAGE_GIF {
        process_gif(file_data, screen_width, screen_height)
    } else {
        process_static_image(&file_data, screen_width, screen_height)
    }
}

/// Our customized GIF processing implementation
fn process_gif(
    file_data: Vec<u8>,
    screen_width: u32,
    screen_height: u32,
) -> Result<(Mime, Vec<u8>)> {
    // The collector and writer must run on separate threads: gifski streams frames from the
    // collector to the writer through an internal channel, so both must make progress at once.
    let (collector, writer) = gifski::new(gifski::Settings {
        width: None,
        height: None,
        quality: 100,
        fast: false,
        repeat: gifski::Repeat::Infinite,
    })?;
    let collector_handle: JoinHandle<Result<()>> = std::thread::spawn(move || {
        let mut decoder = GifDecoder::new(Cursor::new(file_data))?;
        decoder.set_limits(upload_limits())?;
        let (width, height) = decoder.dimensions();
        let max_frames = max_gif_frames(width, height);
        let mut presentation_timestamp = 0.;
        // Frames are resized as they decode, so only one full-size canvas is held at a time.
        for (index, frame) in decoder.into_frames().enumerate() {
            if index >= max_frames {
                return Err(anyhow!(
                    "A {width}x{height} GIF can have at most {max_frames} frames. \
                    Shorten it or shrink its canvas."
                ));
            }
            let frame = frame?;
            let delay_seconds = frame_delay_seconds(frame.delay());
            let frame_image = fill_screen(
                &image::DynamicImage::from(frame.into_buffer()),
                screen_width,
                screen_height,
                // Unfortunately the better filters have issues with the actual Kraken LCD:
                FilterType::Nearest,
            )?
            .to_rgba8();
            let pixel_count = (screen_width as usize) * (screen_height as usize);
            let mut image_pixels = Vec::with_capacity(pixel_count);
            for pixel in frame_image.pixels() {
                image_pixels.push(rgb::RGBA8::from(pixel.0));
            }
            presentation_timestamp += delay_seconds;
            collector.add_frame_rgba(
                index,
                ImgVec::new(image_pixels, screen_width as usize, screen_height as usize),
                presentation_timestamp,
            )?;
        }
        Ok(())
    });
    let writer_handle: JoinHandle<Result<Vec<u8>>> = std::thread::spawn(move || {
        let mut gif_image_output = Cursor::new(Vec::new());
        writer.write(&mut gif_image_output, &mut gifski::progress::NoProgress {})?;
        Ok(gif_image_output.into_inner())
    });
    // The collector first: when it stops early, its error says why, while the writer's only says
    // that frames ran out. Both threads already run, so the order cannot deadlock.
    collector_handle
        .join()
        .map_err(|_| anyhow!("gif collector thread panicked"))??;
    let data = writer_handle
        .join()
        .map_err(|_| anyhow!("gif writer thread panicked"))??;
    Ok((mime::IMAGE_GIF, data))
}

fn process_static_image(
    file_data: &[u8],
    screen_width: u32,
    screen_height: u32,
) -> Result<(Mime, Vec<u8>)> {
    let mut image_output = Cursor::new(Vec::new());
    let mut reader = ImageReader::new(Cursor::new(file_data)).with_guessed_format()?;
    reader.limits(upload_limits());
    let rgba = fill_screen(
        &reader.decode()?,
        screen_width,
        screen_height,
        FilterType::Lanczos3,
    )?
    .to_rgba8();
    let rgb = flatten_alpha_to_black(&rgba);
    image::DynamicImage::ImageRgb8(rgb).write_to(&mut image_output, image::ImageFormat::Png)?;
    Ok((mime::IMAGE_PNG, image_output.into_inner()))
}

/// Composites an RGBA image onto a black background, producing an RGB image.
/// Uses standard alpha blending: `channel_out = channel * alpha / 255`.
#[allow(clippy::cast_possible_truncation)]
fn flatten_alpha_to_black(rgba: &image::RgbaImage) -> image::RgbImage {
    let (width, height) = rgba.dimensions();
    let mut rgb = image::RgbImage::new(width, height);
    for (x, y, pixel) in rgba.enumerate_pixels() {
        let [r, g, b, a] = pixel.0;
        let alpha = u16::from(a);
        let out_r = (u16::from(r) * alpha / 255) as u8;
        let out_g = (u16::from(g) * alpha / 255) as u8;
        let out_b = (u16::from(b) * alpha / 255) as u8;
        rgb.put_pixel(x, y, image::Rgb([out_r, out_g, out_b]));
    }
    rgb
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Not;

    /// Goal: a static image is decoded, resized to the target dimensions, and re-encoded as PNG,
    /// synchronously and without any async runtime.
    #[test]
    fn process_static_image_resizes_and_encodes_png() {
        let mut src = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            8,
            image::Rgba([10, 20, 30, 255]),
        ))
        .write_to(&mut src, image::ImageFormat::Png)
        .unwrap();

        let (mime_out, data) = process_image(&mime::IMAGE_PNG, src.into_inner(), 32, 24).unwrap();

        assert_eq!(mime_out, mime::IMAGE_PNG);
        let decoded = image::load_from_memory(&data).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (32, 24));
    }

    fn is_limit_error(err: &anyhow::Error) -> bool {
        matches!(
            err.downcast_ref::<image::ImageError>(),
            Some(image::ImageError::Limits(_))
        )
    }

    /// Goal: a GIF whose header claims a huge canvas is refused before its canvas is allocated.
    /// Method: the input the fuzzer found, a two frame 6x4 GIF whose screen size was mutated to
    /// 30214x30326, which made the frame iterator ask for 3.6 GB.
    #[test]
    fn gif_with_a_huge_canvas_is_refused() {
        let gif = vec![
            0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x06, 0x76, 0x76, 0x76, 0x76, 0x76, //
            0x76, 0x76, 0x76, 0x76, 0x76, 0x76, 0x76, 0x76, 0x00, 0x04, 0x00, 0xf0, //
            0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0xff, 0x0b, 0x4e, //
            0x45, 0x54, 0x53, 0x43, 0x41, 0x50, 0x45, 0x32, 0x2e, 0x30, 0x03, 0x01, //
            0x00, 0x00, 0x00, 0x21, 0xf9, 0x04, 0x00, 0x0a, 0x00, 0x00, 0x00, 0x2c, //
            0x00, 0x00, 0x00, 0x00, 0x06, 0x00, 0x04, 0x00, 0x00, 0x02, 0x04, 0x84, //
            0x8f, 0xa9, 0x57, 0x00, 0x21, 0xf9, 0x04, 0x00, 0x0a, 0x00, 0x00, 0x00, //
            0x2c, 0x00, 0x00, 0x00, 0x00, 0x06, 0x00, 0x04, 0x00, 0x80, 0x00, 0x00, //
            0xff, 0x00, 0x00, 0x00, 0x02, 0x04, 0x84, 0x8f, 0xa9, 0x57, 0x00, 0x3b, //
        ];

        let err = process_image(&mime::IMAGE_GIF, gif, 64, 64).unwrap_err();

        assert!(is_limit_error(&err), "{err:#}");
    }

    /// Goal: a GIF with zero frame delays, common in the wild, plays as browsers play it.
    /// Method: two zero delay frames, which tripped gifski's increasing timestamp assertion.
    #[test]
    fn gif_with_zero_frame_delays_is_processed() {
        let mut src = Cursor::new(Vec::new());
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut src);
            for shade in [0, 255] {
                let frame = image::RgbaImage::from_pixel(8, 8, image::Rgba([shade, 0, 0, 255]));
                encoder.encode_frame(image::Frame::new(frame)).unwrap();
            }
        }

        let (_, data) = process_image(&mime::IMAGE_GIF, src.into_inner(), 8, 8).unwrap();

        let frames = GifDecoder::new(Cursor::new(data))
            .unwrap()
            .into_frames()
            .collect_frames()
            .unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].delay().numer_denom_ms(), (100, 1));
    }

    /// Goal: the frames a GIF may decode shrink as its canvas grows, so the work is bounded.
    /// Method: the cap at the frame limit, at 1080p, at the canvas limit, and past the budget.
    #[test]
    fn gif_frames_are_bounded_by_decoded_pixels() {
        assert_eq!(max_gif_frames(320, 320), MAX_GIF_FRAMES);
        assert_eq!(max_gif_frames(1920, 1080), 517);
        assert_eq!(
            max_gif_frames(MAX_SOURCE_DIMENSION, MAX_SOURCE_DIMENSION),
            16
        );
        assert_eq!(max_gif_frames(0, 0), MAX_GIF_FRAMES);
        for (width, height) in [(1, 1), (640, 480), (1920, 1080), (8192, 8192), (8192, 1)] {
            let frames = u64::try_from(max_gif_frames(width, height)).unwrap();
            assert!(frames * u64::from(width) * u64::from(height) <= MAX_GIF_DECODED_PIXELS);
        }
    }

    /// Goal: a GIF past its frame cap is refused, with the cap in the message.
    /// Method: one more 8x8 frame than the cap allows.
    #[test]
    fn gif_past_its_frame_cap_is_refused() {
        let mut src = Cursor::new(Vec::new());
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut src);
            let frame = image::RgbaImage::from_pixel(8, 8, image::Rgba([1, 2, 3, 255]));
            for _ in 0..=max_gif_frames(8, 8) {
                encoder
                    .encode_frame(image::Frame::new(frame.clone()))
                    .unwrap();
            }
        }

        let err = process_image(&mime::IMAGE_GIF, src.into_inner(), 8, 8).unwrap_err();

        let expected = format!("at most {MAX_GIF_FRAMES} frames");
        assert!(err.to_string().contains(&expected), "{err:#}");
    }

    /// Goal: filling the screen crops the source to the screen's shape, centered, before it
    /// scales, so no buffer outgrows the source or the screen.
    /// Method: wide, tall, same shape and thin sources against a square and a wide screen.
    #[test]
    fn fill_crop_keeps_the_centered_screen_shape() {
        assert_eq!(fill_crop(100, 50, 64, 64), (25, 0, 50, 50));
        assert_eq!(fill_crop(50, 100, 64, 64), (0, 25, 50, 50));
        assert_eq!(fill_crop(320, 240, 640, 480), (0, 0, 320, 240));
        assert_eq!(fill_crop(8192, 1, 640, 640), (4095, 0, 1, 1));
        assert_eq!(fill_crop(1, 8192, 640, 480), (0, 4095, 1, 1));
        assert_eq!(fill_crop(100, 100, 320, 240), (0, 12, 100, 75));
    }

    /// Goal: images of any usual shape keep `resize_to_fill`, and so its exact output; only
    /// freak shapes take the crop first path.
    /// Method: photo, phone, ultrawide, panorama and limit sized sources on the largest screen,
    /// then the thin shapes that would scale past the limit.
    #[test]
    fn only_thin_images_skip_resize_to_fill() {
        let usual = [
            (1920, 1080),
            (1080, 1920),
            (3440, 1440),
            (8192, 2048),
            (8192, 8192),
            (1, 1),
        ];
        for (width, height) in usual {
            assert!(
                fill_scales_within_limit(width, height, 640, 640),
                "{width}x{height}"
            );
        }
        for (width, height) in [(8192, 1), (1, 8192), (8192, 8)] {
            assert!(
                fill_scales_within_limit(width, height, 640, 640).not(),
                "{width}x{height}"
            );
        }
    }

    /// Goal: below the limit the output is `resize_to_fill`'s, pixel for pixel.
    /// Method: a wide source on a square screen with each filter.
    #[test]
    fn usual_images_fill_as_resize_to_fill_does() {
        let image = image::DynamicImage::ImageRgba8(image::RgbaImage::from_fn(100, 60, |x, y| {
            image::Rgba([(x * 2) as u8, (y * 4) as u8, ((x ^ y) * 3) as u8, 255])
        }));
        for filter in [FilterType::Nearest, FilterType::Lanczos3] {
            let filled = fill_screen(&image, 240, 240, filter).unwrap();
            assert!(filled == image.resize_to_fill(240, 240, filter));
        }
    }

    /// Goal: a thin image fills a screen without scaling the whole image first.
    /// Method: an 8192x1 PNG on a 640 square screen, which `resize_to_fill` grew to about
    /// 13 GB.
    #[test]
    fn a_thin_image_fills_the_screen() {
        let mut src = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            MAX_SOURCE_DIMENSION,
            1,
            image::Rgba([10, 20, 30, 255]),
        ))
        .write_to(&mut src, image::ImageFormat::Png)
        .unwrap();

        let (_, data) = process_image(&mime::IMAGE_PNG, src.into_inner(), 640, 640).unwrap();

        let decoded = image::load_from_memory(&data).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (640, 640));
    }

    /// Goal: an image with no pixels is refused, not scaled without bound.
    /// Method: a 0x5 image, whose fill ratio is infinite.
    #[test]
    fn an_image_without_pixels_is_refused() {
        let empty = image::DynamicImage::new_rgba8(0, 5);
        assert!(fill_screen(&empty, 64, 64, FilterType::Nearest).is_err());
    }

    /// Goal: the static path is bounded the same way. Method: a BMP header for a 20000 square
    /// image, with no pixel data.
    #[test]
    fn static_image_with_huge_dimensions_is_refused() {
        let side: i32 = 20_000;
        let mut bmp = b"BM".to_vec();
        bmp.extend_from_slice(&[0; 8]);
        bmp.extend_from_slice(&54_u32.to_le_bytes());
        bmp.extend_from_slice(&40_u32.to_le_bytes());
        bmp.extend_from_slice(&side.to_le_bytes());
        bmp.extend_from_slice(&side.to_le_bytes());
        bmp.extend_from_slice(&1_u16.to_le_bytes());
        bmp.extend_from_slice(&24_u16.to_le_bytes());
        bmp.extend_from_slice(&[0; 24]);

        let err = process_image(&mime::IMAGE_BMP, bmp, 64, 64).unwrap_err();

        assert!(is_limit_error(&err), "{err:#}");
    }

    /// Goal: GIF processing runs the gifski collector and writer on their own threads (the path that
    /// previously required a Tokio runtime) and returns a decodable GIF.
    #[test]
    fn process_gif_runs_worker_threads_and_encodes_gif() {
        let mut src = Cursor::new(Vec::new());
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut src);
            encoder
                .encode_frame(image::Frame::new(image::RgbaImage::from_pixel(
                    8,
                    8,
                    image::Rgba([200, 100, 50, 255]),
                )))
                .unwrap();
        }

        let (mime_out, data) = process_image(&mime::IMAGE_GIF, src.into_inner(), 16, 16).unwrap();

        assert_eq!(mime_out, mime::IMAGE_GIF);
        assert!(data.is_empty().not());
        // Output must be a valid GIF.
        GifDecoder::new(Cursor::new(data)).unwrap();
    }
}

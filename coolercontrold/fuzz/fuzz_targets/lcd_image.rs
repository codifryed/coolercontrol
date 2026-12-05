// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Feeds arbitrary bytes to the LCD image processing that every uploaded image goes through.
//!
//! The first byte picks the path: odd takes the GIF path, as an upload sent as `image/gif` does,
//! and even the static path, which guesses the format from the bytes. The rest is the file.

#![no_main]

use libfuzzer_sys::fuzz_target;

/// Real screens are 240 to 640 pixels square. A small one keeps each run fast, and the decode
/// and resize code is the same at any size.
const SCREEN_SIZE: u32 = 64;

fuzz_target!(|data: &[u8]| {
    let Some((&selector, file_data)) = data.split_first() else {
        return;
    };
    let content_type = if selector % 2 == 1 {
        mime::IMAGE_GIF
    } else {
        mime::IMAGE_PNG
    };
    // An error is a refused upload, which is fine. A panic, a hang or a blown memory limit is not.
    let _ = cc_image::process_image(&content_type, file_data.to_vec(), SCREEN_SIZE, SCREEN_SIZE);
});

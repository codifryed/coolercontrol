// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// `main` is the C++ one in main.cpp. Rust's own startup would also ignore SIGPIPE, which
// QtWebEngine's child processes would inherit.
#![no_main]

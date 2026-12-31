// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef APP_H
#define APP_H

#include <cstdint>

#include "rust/cxx.h"

/* What the Rust side calls. `bridge.rs` describes both. */
namespace mini {

struct Monitor;

std::int32_t run(rust::Box<Monitor> monitor, bool trayLink);

void wake();

}  // namespace mini

#endif  // APP_H

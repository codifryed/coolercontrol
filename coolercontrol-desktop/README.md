# Desktop Application

This is the next version of the desktop application. Cargo builds it, so it needs no CMake. It
replaces [`coolercontrol/`](../coolercontrol/README.md), which the stable packages still use.

It has three programs:

- `coolercontrol` is the app that users start. It shows the tray icon and the notifications, and
  starts one of the two windows when it is needed. It is written in Rust and does not use Qt, so it
  takes few resources while no window is open.
- `coolercontrol-window` shows the web UI with Qt WebEngine. It ends shortly after the window is
  hidden. The tray starts it.
- `coolercontrol-mini` is the Mini Monitor, a small window that shows the dashboards without a
  browser engine. The tray starts it instead of the full window if the user chose it.

| Folder    | Content                                                                  |
| --------- | ------------------------------------------------------------------------ |
| `client/` | Rust library: settings, daemon connection, messages between the programs |
| `tray/`   | `coolercontrol`                                                          |
| `mini/`   | `coolercontrol-mini`: Rust decides what to show, C++ draws it with Qt    |
| `window/` | `coolercontrol-window`, in C++ with a Cargo build script                 |

New desktop features go here. `coolercontrol/` only receives fixes, and a fix there usually belongs
here too. `coolercontrol/` will be removed once this version is proven and most downstream packages
build it.

## Build Requirements

- Rust 1.95 or newer
- a C++ compiler
- Qt 6.2 or newer with `qmake` and the development packages for the base, WebEngine and WebChannel
  modules

## Build

```bash
make build
sudo make install
```

The binaries are in `target/release/`. `coolercontrol` prefers the windows beside it, so a build can
be tried without installing it. Quit a running CoolerControl first.

## Packaging

- Install `coolercontrol` in `/usr/bin`, and `coolercontrol-window` and `coolercontrol-mini` in
  `/usr/lib/coolercontrol`, on every distribution. Users do not run those two themselves. With
  another prefix, keep `bin` and `lib/coolercontrol` side by side. A package must hold all three.
- `coolercontrol-mini` embeds the fonts and the logo from `coolercontrol-ui/src/assets/`, so that
  folder must be there for the build.
- Build with `cargo build --locked --release`. `CPPFLAGS`, `CXXFLAGS` and `LDFLAGS` from the
  environment are used.
- For offline builds, `make vendor` in the repository root writes
  `coolercontrol-desktop-vendor.tar.gz`. Unpack it in this directory.
- Debug info is kept for debug packages. Strip the binaries if you do not split it.
- Qt is found with `qmake6` or `qmake` from `PATH`, or with the `QMAKE` environment variable. All Qt
  modules must be under the paths that `qmake -query` prints. On NixOS, use the `qmake` from
  `qt6.env`.

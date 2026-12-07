# rclipboard

[![CI](https://github.com/github/rclipboard/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/github/rclipboard/actions/workflows/ci.yml)
![MSRV: 1.88](https://img.shields.io/badge/MSRV-1.88-blue)
![License: MIT](https://img.shields.io/badge/license-MIT-blue)

A small, typed, native clipboard library for Rust. It reads and writes the
OS clipboard on Windows, macOS, Linux and the BSDs (X11 and Wayland), iOS and
Android. It talks only to the native clipboard APIs, and it never writes to
stdout or stderr.

```rust
use rclipboard::{Clipboard, Options, Selection};

let clipboard = Clipboard::new()?;
clipboard.set_text("hello")?;
assert_eq!(clipboard.get_text()?.as_deref(), Some("hello"));

let primary = Clipboard::with_options(Options::new().selection(Selection::Primary))?;
let secrets = Clipboard::with_options(Options::new().sensitive(true))?;
secrets.set_text("hunter2")?;
```

Typed values: text, HTML, RTF, PNG images and file lists. `formats`, `get_raw` and
`set_raw` use the platform's native format names. Images are PNG bytes; use
the `image` crate to convert them.

Try it with `cargo run --example clip -- formats`.

Use `set_rtf(rtf, plain_text)` to copy RTF bytes with a plain-text alternative.
`get_rtf()` returns `Result<Option<Vec<u8>>>`. The library does not parse RTF
or convert it to text. Windows data can include a trailing NUL and allocation
padding. Android returns `ErrorKind::Unsupported`; RTFD uses the raw API.

```sh
printf '{\\rtf1\\ansi Hello \\b world\\b0}' > hello.rtf
cargo run --example clip -- set-rtf hello.rtf "Hello world"
cargo run --example clip -- get-rtf copied.rtf
```

## Platform notes

- **macOS:** under pasteboard contention, AppKit can log to file descriptor 2
  by itself. The library cannot stop this.
- **iOS:** iOS 16 and later can show an "Allow Paste" prompt when the app reads
  the pasteboard. The getters can trigger it.
- **Android:** the app must initialize `ndk-context` before `Clipboard::new()`,
  and call it on the main thread.
- **Linux and the BSDs:** the crate tries Wayland first, then X11. On X11, the
  data goes to the clipboard manager when the `Clipboard` drops; without one,
  the data is lost.

## Testing

`ci/check-all.sh` runs `cargo fmt --check`, `cargo clippy` for every supported
target, and `cargo test`. `RCLIPBOARD_LIVE=1 cargo test --test live` tests the
real clipboard. On Linux and the BSDs, also set `RCLIPBOARD_LIVE_BACKEND` to
`x11` or `wayland`, the backend that the session uses. Live tests run on macOS,
Windows, and X11 and Wayland in Docker. iOS and Android have `cargo clippy`
checks only.

## License

Licensed under the [MIT license](LICENSE-MIT).

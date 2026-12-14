# rclipboard

[![CI](https://github.com/github/rclipboard/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/github/rclipboard/actions/workflows/ci.yml)
[![docs.rs](https://docs.rs/rclipboard/badge.svg)](https://docs.rs/rclipboard/latest/rclipboard/)
![MSRV: 1.88](https://img.shields.io/badge/MSRV-1.88-blue)
![License: MIT](https://img.shields.io/badge/license-MIT-blue)

`rclipboard` is a Rust library for native clipboard access on Windows, macOS,
iOS, Android, Linux, and BSDs.

## Features

Text, HTML, RTF, images, file paths, and native formats. Supports platform
selections and sensitive-content hints.

## Install

```sh
cargo add rclipboard
```

## Use

```rust
use rclipboard::Clipboard;

fn main() -> rclipboard::Result<()> {
    let clipboard = Clipboard::new()?;
    clipboard.set_text("hello")?;
    assert_eq!(clipboard.get_text()?.as_deref(), Some("hello"));

    clipboard.set_html("<b>hello</b>", "hello")?;
    Ok(())
}
```

## Platform notes

- macOS: AppKit can log to stderr under pasteboard contention.
- iOS: No file paths; reads can prompt on iOS 16 and later.
- Android: Text and HTML only. Initialize `ndk-context` first and use the main thread.
- Linux and BSDs: Tries Wayland, then X11. Clipboard data may not persist after process exit without a clipboard manager.
  After a `Disconnected` error, the `Clipboard` does not recover; create a new one.

Sensitive-content hints vary by platform. Android supports them on API 33 and later.

## Contributing and support

See [CONTRIBUTING.md](CONTRIBUTING.md) to submit changes. See [SUPPORT.md](SUPPORT.md)
for help and issue reporting. See [CODEOWNERS](.github/CODEOWNERS) for maintainers.

## License

This project is available under the [MIT license](LICENSE).

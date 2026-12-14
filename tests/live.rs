//! Tests against the real system clipboard. They run only when
//! `RCLIPBOARD_LIVE=1` is set, and then they never skip.

use std::path::PathBuf;
use std::sync::{Arc, Barrier, Mutex, MutexGuard};

use rclipboard::{Clipboard, ErrorKind, Options, Selection};

/// The live tests share the system clipboard, so they run one at a time.
static LOCK: Mutex<()> = Mutex::new(());

const UNIX_DESKTOP: bool = cfg!(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
));

#[cfg(any(target_os = "macos", target_os = "ios"))]
const RAW_NAMES: [&str; 2] = ["com.github.rclipboard.one", "com.github.rclipboard.two"];
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
const RAW_NAMES: [&str; 2] = [
    "application/x-rclipboard-one",
    "application/x-rclipboard-two",
];

/// Android has no images or file data, and no raw writes. iOS has no file data.
const HAS_IMAGE: bool = !cfg!(target_os = "android");
const HAS_FILES: bool = !cfg!(any(target_os = "android", target_os = "ios"));
const HAS_RAW: bool = !cfg!(target_os = "android");

#[cfg(windows)]
const RTF_NAMES: &[&str] = &["Rich Text Format"];
#[cfg(any(target_os = "macos", target_os = "ios"))]
const RTF_NAMES: &[&str] = &["public.rtf"];
#[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
const RTF_NAMES: &[&str] = &["text/rtf", "application/rtf"];

fn assert_unsupported<T>(result: rclipboard::Result<T>) {
    assert_eq!(result.err().map(|e| e.kind()), Some(ErrorKind::Unsupported));
}

const SENSITIVE_MARKER: Option<&str> = if cfg!(windows) {
    Some("ExcludeClipboardContentFromMonitorProcessing")
} else if cfg!(target_os = "macos") {
    Some("org.nspasteboard.ConcealedType")
} else if UNIX_DESKTOP {
    Some("x-kde-passwordManagerHint")
} else {
    None
};

fn live() -> Option<(MutexGuard<'static, ()>, Clipboard)> {
    if std::env::var_os("RCLIPBOARD_LIVE").is_none_or(|value| value != "1") {
        return None;
    }
    let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let clipboard = Clipboard::new().expect("RCLIPBOARD_LIVE=1, but Clipboard::new() failed");
    Some((guard, clipboard))
}

fn with_selection(selection: Selection) -> rclipboard::Result<Clipboard> {
    Clipboard::with_options(Options::new().selection(selection))
}

/// The backend that `unix.rs` picks depends on the session, so a live run on
/// Linux or a BSD names it in `RCLIPBOARD_LIVE_BACKEND` (`x11` or `wayland`).
fn is_x11() -> bool {
    if !UNIX_DESKTOP {
        return false;
    }
    match std::env::var("RCLIPBOARD_LIVE_BACKEND").as_deref() {
        Ok("x11") => true,
        Ok("wayland") => false,
        other => panic!("set RCLIPBOARD_LIVE_BACKEND to x11 or wayland, got {other:?}"),
    }
}

/// Clears the clipboard. Returns `false` on Android before API 28, which cannot clear.
fn clear(clipboard: &Clipboard) -> bool {
    match clipboard.clear() {
        Ok(()) => true,
        Err(error) if cfg!(target_os = "android") && error.kind() == ErrorKind::Unsupported => {
            false
        }
        Err(error) => panic!("clear failed: {error}"),
    }
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let pixels: Vec<u8> = (0..width as usize * height as usize * 4)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    let mut data = Vec::new();
    let mut encoder = png::Encoder::new(&mut data, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&pixels).unwrap();
    writer.finish().unwrap();
    data
}

#[test]
fn text_round_trip() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    let text = "héllo\nwörld ✓ 日本";
    clipboard.set_text(text).unwrap();
    assert_eq!(clipboard.get_text().unwrap().as_deref(), Some(text));
}

#[test]
fn wayland_reads_plain_text_offer() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    if !UNIX_DESKTOP || is_x11() {
        return;
    }
    let reader = Clipboard::new().unwrap();
    clipboard
        .set_raw(&[("text/plain", "héllo".as_bytes())])
        .unwrap();
    assert_eq!(reader.get_text().unwrap().as_deref(), Some("héllo"));
    clipboard
        .set_raw(&[("text/plain", b"plain"), ("UTF8_STRING", b"preferred")])
        .unwrap();
    assert_eq!(reader.get_text().unwrap().as_deref(), Some("preferred"));
}

#[test]
fn wayland_offers_plain_text_aliases() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    if !UNIX_DESKTOP || is_x11() {
        return;
    }
    let reader = Clipboard::new().unwrap();
    let text = "héllo ✓";
    clipboard.set_text(text).unwrap();
    for name in ["text/plain", "UTF8_STRING"] {
        assert_eq!(
            reader.get_raw(name).unwrap().as_deref(),
            Some(text.as_bytes())
        );
    }
    clipboard.set_html("<b>héllo</b> ✓", text).unwrap();
    for name in ["text/plain", "UTF8_STRING"] {
        assert_eq!(
            reader.get_raw(name).unwrap().as_deref(),
            Some(text.as_bytes())
        );
    }
}

#[test]
fn html_round_trip() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    clipboard
        .set_html("<b>héllo</b> <i>✓</i>", "héllo ✓")
        .unwrap();
    assert_eq!(
        clipboard.get_html().unwrap().as_deref(),
        Some("<b>héllo</b> <i>✓</i>")
    );
    assert_eq!(clipboard.get_text().unwrap().as_deref(), Some("héllo ✓"));
}

#[test]
fn rtf_interoperates_with_native_formats_and_plain_text() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    let rtf = b"{\\rtf1\\ansi\\ansicpg1252 caf\xe9 {\\*\\rclipboard\\bin4 \x00\xff{}}}";
    clipboard.set_text("unchanged").unwrap();
    if cfg!(target_os = "android") {
        assert_unsupported(clipboard.set_rtf(rtf, "caf\u{e9}"));
        assert_unsupported(clipboard.get_rtf());
        assert_eq!(clipboard.get_text().unwrap().as_deref(), Some("unchanged"));
        return;
    }
    let reader = Clipboard::new().unwrap();
    assert_eq!(reader.get_rtf().unwrap(), None);
    clipboard.set_rtf(rtf, "caf\u{e9}").unwrap();
    let formats = reader.formats().unwrap();
    for &name in RTF_NAMES {
        assert!(formats.iter().any(|format| format == name), "{formats:?}");
        let bytes = reader.get_raw(name).unwrap().unwrap();
        if cfg!(windows) {
            assert!(bytes.starts_with(rtf), "{name}: {bytes:?}");
            assert_eq!(bytes[rtf.len()], 0);
        } else {
            assert_eq!(bytes, rtf, "{name}");
        }
    }
    assert_eq!(reader.get_text().unwrap().as_deref(), Some("caf\u{e9}"));

    for &name in RTF_NAMES {
        clipboard.set_raw(&[(name, rtf)]).unwrap();
        let bytes = reader.get_rtf().unwrap().unwrap();
        if cfg!(windows) {
            assert!(bytes.starts_with(rtf), "{bytes:?}");
        } else {
            assert_eq!(bytes, rtf, "{name}");
        }
    }
    clipboard.set_text("plain").unwrap();
    assert_eq!(reader.get_rtf().unwrap(), None);
}

#[cfg(target_os = "macos")]
#[test]
fn rtf_interoperates_with_macos_clipboard_tools() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let Some((_guard, clipboard)) = live() else {
        return;
    };
    let rtf = b"{\\rtf1\\ansi Hello \\b world\\b0}";
    clipboard.set_rtf(rtf, "Hello world").unwrap();
    let output = Command::new("/usr/bin/pbpaste")
        // The legacy "rtf" spelling can select plain text on current macOS.
        .args(["-Prefer", "public.rtf"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, rtf);

    let incoming = b"{\\rtf1\\ansi Native \\i RTF\\i0}";
    let mut child = Command::new("/usr/bin/pbcopy")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let written = child.stdin.take().unwrap().write_all(incoming);
    let status = child.wait().unwrap();
    written.unwrap();
    assert!(status.success(), "{status}");
    assert_eq!(
        clipboard.get_rtf().unwrap().as_deref(),
        Some(incoming.as_slice())
    );
}

#[test]
fn image_round_trip() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    let png = png(3, 2);
    if !HAS_IMAGE {
        assert_unsupported(clipboard.set_image(&png));
        assert_unsupported(clipboard.get_image());
        return;
    }
    clipboard.set_image(&png).unwrap();
    let image = clipboard.get_image().unwrap().unwrap();
    assert_eq!((image.mime, image.data), ("image/png", png));
}

#[test]
fn large_image_round_trip() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    if !HAS_IMAGE {
        return;
    }
    let png = png(2560, 2048);
    assert!(png.len() >= 20_000_000, "{} bytes", png.len());
    clipboard.set_image(&png).unwrap();
    let image = clipboard.get_image().unwrap().unwrap();
    assert!(image.mime == "image/png" && image.data == png);
}

#[test]
fn set_image_adds_native_formats() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    let native = if cfg!(windows) {
        "CF_DIBV5"
    } else if cfg!(target_os = "macos") {
        "public.tiff"
    } else {
        return;
    };
    clipboard.set_text("unchanged").unwrap();
    let error = clipboard.set_image(b"not a PNG").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    assert_eq!(clipboard.get_text().unwrap().as_deref(), Some("unchanged"));

    clipboard.set_image(&png(3, 2)).unwrap();
    let formats = clipboard.formats().unwrap();
    assert!(formats.iter().any(|format| format == native), "{formats:?}");
}

#[test]
fn get_image_reads_other_formats() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    if UNIX_DESKTOP {
        let jpeg = b"\xff\xd8 not decoded";
        clipboard.set_raw(&[("image/jpg", jpeg)]).unwrap();
        let image = clipboard.get_image().unwrap().unwrap();
        assert_eq!(
            (image.mime, image.data.as_slice()),
            ("image/jpeg", &jpeg[..])
        );

        let png = png(1, 1);
        clipboard
            .set_raw(&[("image/gif", b"GIF89a"), ("image/png", &png)])
            .unwrap();
        let image = clipboard.get_image().unwrap().unwrap();
        assert_eq!((image.mime, image.data), ("image/png", png));
    } else if cfg!(target_os = "macos") {
        // Two 1x1 frames: black, then white.
        let gif = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff\
                    !\xf9\x04\x00\x0a\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\
                    !\xf9\x04\x00\x0a\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x4c\x01\x00;";
        clipboard.set_raw(&[("com.compuserve.gif", gif)]).unwrap();
        let image = clipboard.get_image().unwrap();
        assert_eq!(
            image
                .as_ref()
                .map(|image| (image.mime, image.data.as_slice())),
            Some(("image/gif", gif.as_slice()))
        );

        clipboard.set_image(&png(3, 2)).unwrap();
        let tiff = clipboard.get_raw("public.tiff").unwrap().unwrap();
        clipboard
            .set_raw(&[("com.compuserve.gif", gif), ("public.tiff", &tiff)])
            .unwrap();
        let image = clipboard.get_image().unwrap().unwrap();
        assert_eq!(image.mime, "image/png");
        let reader = png::Decoder::new(std::io::Cursor::new(image.data))
            .read_info()
            .unwrap();
        assert_eq!((reader.info().width, reader.info().height), (3, 2));
    } else if cfg!(windows) {
        // An 8-bit DIB: the PNG converter takes only 24 and 32 bits.
        let mut dib = vec![0; 40];
        dib[0] = 40;
        dib[4] = 1;
        dib[8] = 1;
        dib[12] = 1;
        dib[14] = 8;
        dib.extend([0; 256 * 4 + 4]);
        clipboard.set_raw(&[("CF_DIB", &dib)]).unwrap();
        let image = clipboard.get_image().unwrap().unwrap();
        assert_eq!(image.mime, "image/bmp");
        assert!(image.data.starts_with(b"BM"));
        assert!(image.data[14..].starts_with(&dib));
    }
}

#[test]
fn files_round_trip() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let files = vec![root.join("Cargo.toml"), root.join("src").join("lib.rs")];
    if !HAS_FILES {
        assert_unsupported(clipboard.set_files(&files));
        assert_unsupported(clipboard.get_files());
        return;
    }
    clipboard.set_files(&files).unwrap();
    assert_eq!(clipboard.get_files().unwrap(), Some(files));
}

#[test]
fn unix_reads_desktop_file_lists() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    if !UNIX_DESKTOP {
        return;
    }
    let lists: [(&str, &[u8]); 3] = [
        (
            "x-special/gnome-copied-files",
            b"copy\nfile:///a%20b\nfile:///c",
        ),
        (
            "x-special/nautilus-clipboard",
            b"x-special/nautilus-clipboard\ncut\nfile:///a%20b\nfile:///c\n",
        ),
        (
            "application/x-kde4-urilist",
            b"file:///a%20b\r\nfile:///c\r\n",
        ),
    ];
    for (name, list) in lists {
        clipboard.set_raw(&[(name, list)]).unwrap();
        let files = clipboard.get_files().unwrap();
        assert_eq!(
            files,
            Some(vec![PathBuf::from("/a b"), PathBuf::from("/c")]),
            "{name}"
        );
    }
}

#[test]
fn clear_removes_every_value() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    clipboard.set_html("<p>x</p>", "x").unwrap();
    if !clear(&clipboard) {
        return;
    }
    assert_eq!(clipboard.get_text().unwrap(), None);
    assert_eq!(clipboard.get_html().unwrap(), None);
    if HAS_IMAGE {
        assert_eq!(clipboard.get_image().unwrap(), None);
    }
    if HAS_FILES {
        assert_eq!(clipboard.get_files().unwrap(), None);
    }
    if HAS_RAW {
        clipboard.set_raw(&[(RAW_NAMES[0], b"x")]).unwrap();
        clipboard.clear().unwrap();
        assert_eq!(clipboard.get_raw(RAW_NAMES[0]).unwrap(), None);
    }
}

#[test]
fn raw_round_trip() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    let [one, two] = RAW_NAMES;
    let (one_data, two_data): (&[u8], &[u8]) = (b"\x00\x01first", b"second\xFF");
    if !HAS_RAW {
        assert_unsupported(clipboard.set_raw(&[(one, one_data)]));
        assert_unsupported(clipboard.get_raw(one));
        return;
    }
    clipboard
        .set_raw(&[(one, one_data), (two, two_data)])
        .unwrap();
    let formats = clipboard.formats().unwrap();
    assert!(formats.iter().any(|f| f == one), "{formats:?}");
    assert!(formats.iter().any(|f| f == two), "{formats:?}");
    for (name, data) in [(one, one_data), (two, two_data)] {
        let read = clipboard.get_raw(name).unwrap().unwrap();
        if cfg!(windows) {
            assert!(read.starts_with(data), "{name}: {read:?}");
        } else {
            assert_eq!(read, data, "{name}");
        }
    }
}

#[test]
fn raw_rejects_repeated_and_empty_names() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    let [one, two] = RAW_NAMES;
    let invalid: [&[(&str, &[u8])]; 3] = [
        &[(one, b"a"), (one, b"b")],
        &[(one, b"a"), (two, b"b"), (one, b"c")],
        &[("", b"a")],
    ];
    for items in invalid {
        assert_eq!(
            clipboard.set_raw(items).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }
    assert_eq!(
        clipboard.get_raw("").unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
}

#[test]
fn sensitive_write_adds_the_marker() {
    let Some((_guard, _clipboard)) = live() else {
        return;
    };
    let secrets = Clipboard::with_options(Options::new().sensitive(true)).unwrap();
    secrets.set_text("secret").unwrap();
    assert_eq!(secrets.get_text().unwrap().as_deref(), Some("secret"));
    if let Some(marker) = SENSITIVE_MARKER {
        let formats = secrets.formats().unwrap();
        assert!(formats.iter().any(|f| f == marker), "{formats:?}");
    }
    if clear(&secrets) {
        assert_eq!(secrets.formats().unwrap(), Vec::<String>::new());
    }
}

#[test]
fn set_replaces_the_whole_clipboard() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    clipboard.set_html("<p>x</p>", "x").unwrap();
    clipboard.set_text("y").unwrap();
    assert_eq!(clipboard.get_html().unwrap(), None);
}

#[test]
fn invalid_input_leaves_the_clipboard_unchanged() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    let [one, _] = RAW_NAMES;
    clipboard.set_text("a").unwrap();
    let error = clipboard.set_raw(&[(one, b"x"), (one, b"y")]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    if is_x11() {
        let error = clipboard
            .set_raw(&[("a", b"x"), ("INCR", b"y")])
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }
    assert_eq!(clipboard.get_text().unwrap().as_deref(), Some("a"));
}

#[test]
fn wayland_reads_survive_source_replacement() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    if !UNIX_DESKTOP || is_x11() {
        return;
    }

    let clipboard = Arc::new(clipboard);
    clipboard.set_text("alpha").unwrap();
    let writer = Arc::clone(&clipboard);
    let start = Arc::new(Barrier::new(2));
    std::thread::scope(|scope| {
        let writer_start = Arc::clone(&start);
        scope.spawn(move || {
            writer_start.wait();
            for index in 0..256 {
                writer
                    .set_text(if index % 2 == 0 { "alpha" } else { "beta" })
                    .unwrap();
            }
        });

        start.wait();
        for _ in 0..256 {
            let text = clipboard.get_text().unwrap().unwrap();
            assert!(matches!(text.as_str(), "alpha" | "beta"), "{text:?}");
        }
    });
}

#[test]
fn unix_selections() {
    let Some((_guard, clipboard)) = live() else {
        return;
    };
    if !UNIX_DESKTOP {
        return;
    }
    if !is_x11() {
        // Wayland has no secondary selection.
        assert_unsupported(with_selection(Selection::Secondary));
        return;
    }
    let primary = with_selection(Selection::Primary).unwrap();
    let secondary = with_selection(Selection::Secondary).unwrap();
    clipboard.set_text("clipboard").unwrap();
    primary.set_text("primary").unwrap();
    secondary.set_text("secondary").unwrap();
    assert_eq!(clipboard.get_text().unwrap().as_deref(), Some("clipboard"));
    assert_eq!(primary.get_text().unwrap().as_deref(), Some("primary"));
    assert_eq!(secondary.get_text().unwrap().as_deref(), Some("secondary"));
}

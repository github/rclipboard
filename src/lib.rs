//! A small, typed, native clipboard library.
//!
//! `rclipboard` reads and writes the native OS clipboard on Windows, macOS,
//! Linux and the BSDs (X11 and Wayland), iOS and Android. It never writes to
//! stdout or stderr.
//!
//! ```no_run
//! # fn main() -> rclipboard::Result<()> {
//! let clipboard = rclipboard::Clipboard::new()?;
//! clipboard.set_text("hello")?;
//! assert_eq!(clipboard.get_text()?.as_deref(), Some("hello"));
//! # Ok(())
//! # }
//! ```

mod codec;
mod error;
mod platform;

use std::path::PathBuf;
use std::sync::Arc;

pub use error::{Error, ErrorKind, Result};
use platform::{Backend, Failure, Kind};

/// A handle to a system clipboard.
pub struct Clipboard {
    backend: Box<dyn Backend>,
    failure: Failure,
}

/// An encoded image from [`Clipboard::get_image`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Image {
    /// `image/png`, `image/jpeg`, `image/webp`, `image/gif`, `image/bmp` or `image/tiff`.
    pub mime: &'static str,
    /// The encoded bytes.
    pub data: Vec<u8>,
}

/// Options for [`Clipboard::with_options`].
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub(crate) selection: Selection,
    pub(crate) sensitive: bool,
}

/// The clipboard selection that a [`Clipboard`] uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Selection {
    /// The system clipboard (copy and paste).
    #[default]
    Clipboard,
    /// The X11 or Wayland primary selection (middle-click paste).
    Primary,
    /// The X11 secondary selection.
    Secondary,
}

impl Options {
    /// The default options.
    pub fn new() -> Options {
        Options::default()
    }

    /// Default: `Selection::Clipboard`.
    pub fn selection(mut self, selection: Selection) -> Options {
        self.selection = selection;
        self
    }

    /// Mark each write as sensitive, so that clipboard history and sync skip it.
    /// A hint: platforms with no mechanism ignore it. Default: false.
    pub fn sensitive(mut self, sensitive: bool) -> Options {
        self.sensitive = sensitive;
        self
    }
}

impl Clipboard {
    /// The system clipboard. Same as `with_options(Options::new())`.
    /// On Android, the app must initialize `ndk-context` before calling this.
    /// Otherwise, `ndk-context` panics and its default panic hook may print.
    /// On Android, call it on the main thread; a Java exception becomes `Os`.
    pub fn new() -> Result<Clipboard> {
        Clipboard::with_options(Options::new())
    }

    /// A clipboard with these options. Err(Unsupported) if this platform
    /// does not have the selected selection. The Android notes on `new()` apply here too.
    pub fn with_options(options: Options) -> Result<Clipboard> {
        let failure = Failure::default();
        let backend = platform::new(&options, Arc::clone(&failure))?;
        Ok(Clipboard { backend, failure })
    }

    /// The text on the clipboard, or `None` if it has none.
    pub fn get_text(&self) -> Result<Option<String>> {
        Ok(self.get(Kind::Text)?.map(utf8))
    }

    /// The HTML on the clipboard, or `None` if it has none.
    pub fn get_html(&self) -> Result<Option<String>> {
        Ok(self.get(Kind::Html)?.map(utf8))
    }

    /// The RTF bytes on the clipboard, or `None` if it has none.
    /// The bytes are not parsed or decoded. On Windows they can include a
    /// trailing NUL and allocation padding. Returns `Unsupported` on Android.
    pub fn get_rtf(&self) -> Result<Option<Vec<u8>>> {
        self.get(Kind::Rtf)
    }

    /// The image on the clipboard, or `None` if it has none. PNG comes first.
    /// Other formats come back as offered: JPEG, WebP, GIF, BMP or TIFF on
    /// Linux and the BSDs, and JPEG, TIFF or GIF on iOS. Windows returns a
    /// bitmap that it cannot convert to PNG as BMP. macOS reads GIF as offered
    /// when the clipboard does not explicitly offer PNG or TIFF. It converts
    /// explicitly offered TIFF to PNG.
    /// Returns `Unsupported` on Android.
    pub fn get_image(&self) -> Result<Option<Image>> {
        self.backend()?.get_image()
    }

    /// The file paths on the clipboard, or `None` if it has none. Linux and
    /// the BSDs also read the GNOME, Nautilus and KDE file list formats.
    pub fn get_files(&self) -> Result<Option<Vec<PathBuf>>> {
        Ok(self
            .get(Kind::Files)?
            .map(|list| codec::uri_list::decode(&list))
            .filter(|files| !files.is_empty()))
    }

    /// Replaces the clipboard with this text.
    pub fn set_text(&self, text: &str) -> Result<()> {
        self.set(&[(Kind::Text, text.as_bytes())])
    }

    /// Writes HTML and its plain-text alternative in one change.
    pub fn set_html(&self, html: &str, alt_text: &str) -> Result<()> {
        self.set(&[
            (Kind::Html, html.as_bytes()),
            (Kind::Text, alt_text.as_bytes()),
        ])
    }

    /// Writes RTF and its plain-text alternative in one change.
    /// The caller supplies both representations; the library does not parse
    /// or validate the RTF. Returns `Unsupported` on Android.
    pub fn set_rtf(&self, rtf: &[u8], alt_text: &str) -> Result<()> {
        self.set(&[(Kind::Rtf, rtf), (Kind::Text, alt_text.as_bytes())])
    }

    /// Replaces the clipboard with this PNG image. Windows also writes
    /// `CF_DIBV5` and macOS also writes TIFF, for apps that do not read PNG.
    /// There, an invalid PNG gives `InvalidInput`. Returns `Unsupported` on Android.
    pub fn set_image(&self, png: &[u8]) -> Result<()> {
        self.set(&[(Kind::Png, png)])
    }

    /// Replaces the clipboard with these absolute file paths.
    pub fn set_files(&self, files: &[PathBuf]) -> Result<()> {
        if files.is_empty() {
            return self.set(&[]);
        }
        let list = codec::uri_list::encode(files)?;
        self.set(&[(Kind::Files, &list)])
    }

    /// Removes all data from the clipboard.
    pub fn clear(&self) -> Result<()> {
        self.set(&[])
    }

    /// The native format names on the clipboard now. Names are platform-specific.
    pub fn formats(&self) -> Result<Vec<String>> {
        self.backend()?.formats()
    }

    /// The bytes of one native format, unchanged. On Windows the bytes can have
    /// trailing padding, because the OS rounds the memory block size up.
    pub fn get_raw(&self, format: &str) -> Result<Option<Vec<u8>>> {
        if format.is_empty() {
            return Err(Error::new(ErrorKind::InvalidInput, "empty format name"));
        }
        self.get(Kind::Raw(format))
    }

    /// Replaces the clipboard with these native formats. Each name can appear once.
    pub fn set_raw(&self, items: &[(&str, &[u8])]) -> Result<()> {
        for (i, (name, _)) in items.iter().enumerate() {
            if name.is_empty() {
                return Err(Error::new(ErrorKind::InvalidInput, "empty format name"));
            }
            if items[..i].iter().any(|(other, _)| other == name) {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("repeated format name {name:?}"),
                ));
            }
        }
        let items: Vec<_> = items
            .iter()
            .map(|&(name, data)| (Kind::Raw(name), data))
            .collect();
        self.set(&items)
    }

    fn backend(&self) -> Result<&dyn Backend> {
        match self.failure.get() {
            Some(message) => Err(Error::new(ErrorKind::Disconnected, message.clone())),
            None => Ok(self.backend.as_ref()),
        }
    }

    fn get(&self, kind: Kind<'_>) -> Result<Option<Vec<u8>>> {
        self.backend()?.get(kind)
    }

    fn set(&self, items: &[(Kind<'_>, &[u8])]) -> Result<()> {
        self.backend()?.set(items)
    }
}

fn utf8(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

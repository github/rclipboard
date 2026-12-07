//! The internal backend trait and the platform selection.

use std::sync::{Arc, OnceLock};

use crate::Options;
use crate::error::Result;

#[cfg(target_os = "android")]
mod android;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;
#[cfg(target_os = "ios")]
mod ios;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
mod unix;
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
mod wayland;
#[cfg(windows)]
mod windows;
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
mod x11;

#[cfg(not(any(
    windows,
    target_os = "macos",
    target_os = "ios",
    target_os = "android",
    target_os = "linux",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
)))]
compile_error!("rclipboard does not support this target");

/// The error slot that a `Clipboard` shares with its backend. Clipboard-serving
/// threads store their first `Os` error message here; later calls return it.
pub(crate) type Failure = Arc<OnceLock<String>>;

pub(crate) trait Backend: Send + Sync {
    fn formats(&self) -> Result<Vec<String>>;
    fn get(&self, kind: Kind<'_>) -> Result<Option<Vec<u8>>>;
    /// Replaces the clipboard with these items. An empty slice clears it.
    fn set(&self, items: &[(Kind<'_>, &[u8])]) -> Result<()>;
}

/// The value kinds that a backend reads and writes. `Text` and `Html` are
/// UTF-8, `Rtf` holds opaque bytes, `Files` is a CRLF-separated `text/uri-list`,
/// and `Raw` is a native format, unchanged.
pub(crate) enum Kind<'a> {
    Text,
    Html,
    Rtf,
    Png,
    Files,
    Raw(&'a str),
}

pub(crate) fn new(options: &Options, failure: Failure) -> Result<Box<dyn Backend>> {
    #[cfg(windows)]
    let backend: Box<dyn Backend> = Box::new(windows::Windows::new(options, failure)?);
    #[cfg(target_os = "macos")]
    let backend: Box<dyn Backend> = Box::new(macos::Macos::new(options, failure)?);
    #[cfg(target_os = "ios")]
    let backend: Box<dyn Backend> = Box::new(ios::Ios::new(options, failure)?);
    #[cfg(target_os = "android")]
    let backend: Box<dyn Backend> = Box::new(android::Android::new(options, failure)?);
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    let backend = unix::new(options, failure)?;
    Ok(backend)
}

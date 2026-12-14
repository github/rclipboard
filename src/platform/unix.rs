//! Linux and BSD: try Wayland, then X11.

use std::env;
use std::fmt::Display;
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::wayland::Wayland;
use super::x11::X11;
use super::{Backend, Failure, Kind, mime};
use crate::codec::uri_list::to_gnome_copied_files;
use crate::error::{Error, ErrorKind, Result};
use crate::{Image, Options};

pub(crate) fn new(options: &Options, failure: Failure) -> Result<Box<dyn Backend>> {
    let mut error = Error::new(
        ErrorKind::NoBackend,
        "neither WAYLAND_DISPLAY nor DISPLAY is set",
    );
    if is_set("WAYLAND_DISPLAY") {
        match Wayland::new(options, Arc::clone(&failure)) {
            Ok(wayland) => return Ok(Box::new(wayland)),
            Err(e) if e.kind() == ErrorKind::NoBackend => error = e,
            Err(e) => return Err(e),
        }
    }
    if is_set("DISPLAY") {
        return Ok(Box::new(X11::new(options, failure)?));
    }
    Err(error)
}

fn is_set(name: &str) -> bool {
    env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// The no-progress limit for transfers and handoffs (design rule 3).
pub(super) const TIMEOUT: Duration = Duration::from_secs(5);
/// The maximum size accepted from a clipboard owner.
pub(super) const MAX_TRANSFER_BYTES: usize = 1 << 30;

pub(super) fn oversized_transfer() -> Error {
    Error::new(ErrorKind::Os, "clipboard data is too large")
}

pub(super) fn append_limited(data: &mut Vec<u8>, chunk: &[u8], limit: usize) -> Result<()> {
    let size = data
        .len()
        .checked_add(chunk.len())
        .filter(|&size| size <= limit)
        .ok_or_else(oversized_transfer)?;
    if size > data.capacity() {
        let capacity = data.capacity().saturating_mul(2).min(limit).max(size);
        data.try_reserve_exact(capacity - data.len()).map_err(os)?;
    }
    data.extend_from_slice(chunk);
    Ok(())
}

pub(super) const TEXT: &str = "text/plain;charset=utf-8";
pub(super) const HTML: &str = "text/html";
pub(super) const RTF: [&str; 2] = ["text/rtf", "application/rtf"];
pub(super) const PNG: &str = mime::PNG;
pub(super) const URI_LIST: &str = "text/uri-list";
pub(super) const GNOME_FILES: &str = "x-special/gnome-copied-files";
/// File list formats in the order that `get_files` prefers. KDE puts local
/// paths in `text/uri-list` and its original URLs in the KDE format.
pub(super) const FILES: [&str; 4] = [
    URI_LIST,
    GNOME_FILES,
    "x-special/nautilus-clipboard",
    "application/x-kde4-urilist",
];
const MARKER: &str = "x-kde-passwordManagerHint";

/// Image formats in the order that `get_image` prefers, each with its MIME type.
const IMAGES: [(&str, &str); 8] = [
    (PNG, mime::PNG),
    ("image/jpeg", mime::JPEG),
    ("image/jpg", mime::JPEG),
    ("image/webp", mime::WEBP),
    ("image/gif", mime::GIF),
    ("image/bmp", mime::BMP),
    ("image/x-bmp", mime::BMP),
    ("image/tiff", mime::TIFF),
];

/// The image formats, in order, for a backend's `get_first`.
pub(super) fn image_names() -> [&'static str; IMAGES.len()] {
    IMAGES.map(|(name, _)| name)
}

/// The image that `get_first(&image_names())` found.
pub(super) fn image((index, data): (usize, Vec<u8>)) -> Image {
    Image {
        mime: IMAGES[index].1,
        data,
    }
}

/// Native formats, each with its bytes.
pub(super) type Items<N> = Vec<(N, Arc<[u8]>)>;

/// The native formats for a write, each with its bytes. `text` names the text formats.
pub(super) fn native_items(
    items: &[(Kind<'_>, &[u8])],
    text: &[&str],
    sensitive: bool,
) -> Items<String> {
    let mut native = Vec::new();
    for &(ref kind, data) in items {
        let data: Arc<[u8]> = Arc::from(data);
        let mut push = |name: &str, data: Arc<[u8]>| native.push((name.to_owned(), data));
        match *kind {
            Kind::Text => text.iter().for_each(|name| push(name, Arc::clone(&data))),
            Kind::Html => push(HTML, data),
            Kind::Rtf => RTF.iter().for_each(|name| push(name, Arc::clone(&data))),
            Kind::Png => push(PNG, data),
            Kind::Files => {
                push(GNOME_FILES, to_gnome_copied_files(&data).into());
                push(URI_LIST, data);
            }
            Kind::Raw(name) => push(name, data),
        }
    }
    if sensitive && !native.is_empty() && !native.iter().any(|(name, _)| name == MARKER) {
        native.push((MARKER.to_owned(), Arc::from(&b"secret"[..])));
    }
    native
}

pub(super) fn os(error: impl Display) -> Error {
    Error::new(ErrorKind::Os, error.to_string())
}

/// Wakes an event thread that waits in [`poll`].
pub(super) struct Waker(UnixStream);

/// The event thread's end of a [`Waker`].
pub(super) struct Wakeup(UnixStream);

pub(super) fn waker() -> io::Result<(Waker, Wakeup)> {
    let (waker, wakeup) = UnixStream::pair()?;
    wakeup.set_nonblocking(true)?;
    Ok((Waker(waker), Wakeup(wakeup)))
}

impl Waker {
    pub(super) fn wake(&self) {
        // MSG_NOSIGNAL: the event thread may have exited and closed its end.
        // A full buffer already holds a wakeup, so a failed send loses nothing.
        unsafe {
            libc::send(
                self.0.as_raw_fd(),
                [0u8].as_ptr().cast(),
                1,
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
    }
}

impl Wakeup {
    pub(super) fn fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }

    pub(super) fn drain(&self) {
        let mut buf = [0; 64];
        while matches!((&self.0).read(&mut buf), Ok(n) if n > 0) {}
    }
}

/// Waits until one of `fds` is ready for `events` or has an error, or until
/// `deadline`. Returns which fds are ready.
pub(super) fn poll<const N: usize>(
    fds: [BorrowedFd<'_>; N],
    events: libc::c_short,
    deadline: Option<Instant>,
) -> io::Result<[bool; N]> {
    let mut pollfds = fds.map(|fd| libc::pollfd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    });
    loop {
        let timeout = deadline.map_or(-1, |deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as libc::c_int
        });
        let result = unsafe { libc::poll(pollfds.as_mut_ptr(), N as libc::nfds_t, timeout) };
        if result >= 0 {
            return Ok(pollfds.map(|fd| fd.revents != 0));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_transfer_growth_stops_at_the_limit() {
        let mut data = vec![1, 2, 3, 4];
        append_limited(&mut data, &[5, 6], 6).unwrap();
        assert_eq!(data, [1, 2, 3, 4, 5, 6]);
        assert_eq!(data.capacity(), 6);
        let error = append_limited(&mut data, &[7], 6).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Os);
        assert_eq!(data, [1, 2, 3, 4, 5, 6]);
    }
}

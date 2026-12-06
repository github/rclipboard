//! `text/uri-list` and `x-special/gnome-copied-files` data to and from paths.

use std::path::{Path, PathBuf};

use crate::error::{Error, ErrorKind, Result};

/// The paths in `text/uri-list` or `x-special/gnome-copied-files` data.
/// URIs that do not name a local file are skipped.
pub(crate) fn decode(list: &[u8]) -> Vec<PathBuf> {
    uris(&String::from_utf8_lossy(list))
        .filter_map(uri_to_path)
        .collect()
}

/// A `text/uri-list` with one `file://` URI per path, CRLF separated.
pub(crate) fn encode(paths: &[PathBuf]) -> Result<Vec<u8>> {
    let uris = paths
        .iter()
        .map(|path| path_to_uri(path))
        .collect::<Result<Vec<_>>>()?;
    Ok(uris.join("\r\n").into_bytes())
}

/// Converts a `text/uri-list` into `x-special/gnome-copied-files` data.
#[cfg_attr(
    not(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )),
    allow(dead_code)
)]
pub(crate) fn to_gnome_copied_files(uri_list: &[u8]) -> Vec<u8> {
    let mut data = String::from("copy");
    for uri in uris(&String::from_utf8_lossy(uri_list)) {
        data.push('\n');
        data.push_str(uri);
    }
    data.into_bytes()
}

/// Converts an absolute Windows path, as UTF-16, into a `file://` URI.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_path_to_uri(path: &[u16]) -> Result<String> {
    let path = String::from_utf16(path)
        .map_err(|_| invalid("path is not valid Unicode"))?
        .replace('/', "\\");
    let path = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        if !is_drive_path(rest) {
            return Err(invalid("unsupported verbatim path"));
        }
        rest.to_owned()
    } else if path.starts_with(r"\\.\") {
        return Err(invalid("device paths are not files"));
    } else {
        path
    };
    if is_drive_path(&path) {
        return Ok(format!(
            "file:///{}",
            percent_encode(path.replace('\\', "/").as_bytes())
        ));
    }
    match path
        .strip_prefix(r"\\")
        .and_then(|unc| unc.split_once('\\'))
    {
        // Hosts `.` and `?` would make device or verbatim paths, not UNC paths.
        Some((host, share)) if !matches!(host, "" | "." | "?") && !share.is_empty() => Ok(format!(
            "file://{}/{}",
            percent_encode(host.as_bytes()),
            percent_encode(share.replace('\\', "/").as_bytes())
        )),
        _ => Err(invalid("path is not absolute")),
    }
}

/// Converts a `file://` URI into a Windows path, or `None` if it names no
/// local or UNC file or is not valid Unicode.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn uri_to_windows_path(uri: &str) -> Option<String> {
    let (host, path) = split_file_uri(uri)?;
    let path = String::from_utf8(percent_decode(path))
        .ok()?
        .replace('/', "\\");
    if is_local(host) {
        let drive = path.strip_prefix('\\')?;
        if is_drive_path(drive) {
            return Some(drive.to_owned());
        }
        // `file://localhost/share` is the UNC path `\\localhost\share`.
        if host.is_empty() {
            return None;
        }
    }
    let host = String::from_utf8(percent_decode(host)).ok()?;
    let unc_host =
        !host.is_empty() && !matches!(host.as_str(), "." | "?") && !host.contains(['\\', '/']);
    (path.len() > 1 && unc_host).then(|| format!(r"\\{host}{path}"))
}

#[cfg(unix)]
fn path_to_uri(path: &Path) -> Result<String> {
    use std::os::unix::ffi::OsStrExt;
    if !path.is_absolute() {
        return Err(invalid("path is not absolute"));
    }
    Ok(format!(
        "file://{}",
        percent_encode(path.as_os_str().as_bytes())
    ))
}

#[cfg(unix)]
fn uri_to_path(uri: &str) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let (host, path) = split_file_uri(uri)?;
    (is_local(host) && !path.is_empty())
        .then(|| PathBuf::from(OsString::from_vec(percent_decode(path))))
}

#[cfg(windows)]
fn path_to_uri(path: &Path) -> Result<String> {
    use std::os::windows::ffi::OsStrExt;
    windows_path_to_uri(&path.as_os_str().encode_wide().collect::<Vec<_>>())
}

#[cfg(windows)]
fn uri_to_path(uri: &str) -> Option<PathBuf> {
    uri_to_windows_path(uri).map(PathBuf::from)
}

/// The URI lines, without comments and without the GNOME `copy` or `cut` line.
fn uris(list: &str) -> impl Iterator<Item = &str> {
    list.lines()
        .map(str::trim)
        .enumerate()
        .filter(|&(i, line)| {
            !(line.is_empty()
                || line.starts_with('#')
                || (i == 0 && (line == "copy" || line == "cut")))
        })
        .map(|(_, line)| line)
}

/// The host and the percent-encoded path of a `file://` URI.
fn split_file_uri(uri: &str) -> Option<(&str, &str)> {
    let scheme = "file://";
    if !uri.get(..scheme.len())?.eq_ignore_ascii_case(scheme) {
        return None;
    }
    let rest = &uri[scheme.len()..];
    Some(rest.split_at(rest.find('/').unwrap_or(rest.len())))
}

fn is_local(host: &str) -> bool {
    host.is_empty() || host.eq_ignore_ascii_case("localhost")
}

fn is_drive_path(path: &str) -> bool {
    matches!(path.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
}

fn percent_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len());
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || b"-._~/:".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(byte)) => {
                decoded.push(byte);
                i += 3;
            }
            (byte, _) => {
                decoded.push(byte);
                i += 1;
            }
        }
    }
    decoded
}

fn invalid(message: &str) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(path: &str) -> Vec<u16> {
        path.encode_utf16().collect()
    }

    #[cfg(unix)]
    #[test]
    fn gnome_copy_header_and_comments_are_skipped() {
        let gnome = b"copy\nfile:///a/b\nfile:///c";
        assert_eq!(decode(gnome), [PathBuf::from("/a/b"), PathBuf::from("/c")]);
        let list = b"# a comment\r\nfile:///a\r\n\r\n#file:///b\r\nfile://localhost/c\r\n";
        assert_eq!(decode(list), [PathBuf::from("/a"), PathBuf::from("/c")]);
    }

    #[cfg(unix)]
    #[test]
    fn percent_encoded_spaces_and_non_utf8_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let path = PathBuf::from(OsStr::from_bytes(b"/a b/\xFF%.txt"));
        let list = encode(std::slice::from_ref(&path)).unwrap();
        assert_eq!(list, b"file:///a%20b/%FF%25.txt");
        assert_eq!(decode(&list), [path]);
    }

    #[cfg(unix)]
    #[test]
    fn percent_sign_without_two_hex_digits_is_literal() {
        assert_eq!(decode(b"file:///a%+1b%2"), [PathBuf::from("/a%+1b%2")]);
    }

    #[cfg(unix)]
    #[test]
    fn non_file_uris_are_skipped() {
        let list = b"http://example.com/a\r\nfile://remote/b\r\nfile:///c\r\nmailto:x@y";
        assert_eq!(decode(list), [PathBuf::from("/c")]);
    }

    #[cfg(unix)]
    #[test]
    fn encode_joins_with_crlf() {
        let list = encode(&[PathBuf::from("/a"), PathBuf::from("/b")]).unwrap();
        assert_eq!(list, b"file:///a\r\nfile:///b");
    }

    #[test]
    fn relative_path_is_invalid_input() {
        let error = encode(&[PathBuf::from("relative/path")]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn gnome_encoder() {
        let data = to_gnome_copied_files(b"file:///a\r\nfile:///b%20c");
        assert_eq!(data, b"copy\nfile:///a\nfile:///b%20c");
    }

    #[test]
    fn windows_drive_paths() {
        assert_eq!(windows_path_to_uri(&wide(r"C:\x")).unwrap(), "file:///C:/x");
        assert_eq!(
            uri_to_windows_path("file:///C:/x").as_deref(),
            Some(r"C:\x")
        );
        assert_eq!(
            windows_path_to_uri(&wide(r"C:\a b\ü")).unwrap(),
            "file:///C:/a%20b/%C3%BC"
        );
        assert_eq!(
            uri_to_windows_path("file:///C:/a%20b/%C3%BC").as_deref(),
            Some(r"C:\a b\ü")
        );
    }

    #[test]
    fn windows_unc_paths() {
        assert_eq!(
            windows_path_to_uri(&wide(r"\\server\share")).unwrap(),
            "file://server/share"
        );
        assert_eq!(
            uri_to_windows_path("file://server/share").as_deref(),
            Some(r"\\server\share")
        );
        assert_eq!(uri_to_windows_path("file://./pipe/x"), None);
        for uri in [
            "file://%3F/C:/x",
            "file://.%5Cpipe/x",
            "file://.\\pipe/x",
            "file://%3F%5CC:/x",
            "file://.%2Fpipe/x",
        ] {
            assert_eq!(uri_to_windows_path(uri), None, "{uri}");
        }
        let localhost = r"\\localhost\c$\dir\f";
        let uri = windows_path_to_uri(&wide(localhost)).unwrap();
        assert_eq!(uri_to_windows_path(&uri).as_deref(), Some(localhost));
    }

    #[test]
    fn windows_verbatim_paths() {
        assert_eq!(
            windows_path_to_uri(&wide(r"\\?\C:\x")).unwrap(),
            "file:///C:/x"
        );
        assert_eq!(
            windows_path_to_uri(&wide(r"\\?\UNC\server\share")).unwrap(),
            "file://server/share"
        );
        assert_eq!(
            windows_path_to_uri(&wide("//?/C:/x")).unwrap(),
            "file:///C:/x"
        );
        for path in [
            r"\\?\Volume{1}\x",
            r"\\.\pipe\x",
            "//./pipe/x",
            r"\\?\UNC\.\pipe\x",
            r"\\?\UNC\?\C:\x",
            r"x\y",
            r"\x",
        ] {
            let error = windows_path_to_uri(&wide(path)).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput, "{path}");
        }
    }

    #[test]
    fn windows_unpaired_surrogate_is_invalid_input() {
        let mut path = wide(r"C:\x");
        path.push(0xD800);
        let error = windows_path_to_uri(&path).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn windows_read_skips_non_unicode_and_non_files() {
        assert_eq!(uri_to_windows_path("file:///C:/%FF"), None);
        assert_eq!(uri_to_windows_path("file:///x"), None);
        assert_eq!(uri_to_windows_path("http://server/share"), None);
    }
}

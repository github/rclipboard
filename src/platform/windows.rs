//! The Windows backend.

use std::borrow::Cow;
use std::io;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GlobalFree, HWND};
use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardFormatNameW, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Ole::{
    CF_BITMAP, CF_DIB, CF_DIBV5, CF_DIF, CF_DSPBITMAP, CF_DSPENHMETAFILE, CF_DSPMETAFILEPICT,
    CF_DSPTEXT, CF_ENHMETAFILE, CF_HDROP, CF_LOCALE, CF_METAFILEPICT, CF_OEMTEXT, CF_OWNERDISPLAY,
    CF_PALETTE, CF_PENDATA, CF_RIFF, CF_SYLK, CF_TEXT, CF_TIFF, CF_UNICODETEXT, CF_WAVE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE};

use super::{Backend, Failure, Kind, mime};
use crate::codec::{cf_html, dib};
use crate::error::{Error, ErrorKind, Result};
use crate::{Image, Options, Selection};

const TIMEOUT: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_millis(10);
const MARKER: &str = "ExcludeClipboardContentFromMonitorProcessing";

macro_rules! predefined {
    ($($name:ident),* $(,)?) => { [$(($name as u32, stringify!($name))),*] };
}

/// The predefined formats that have a name.
const PREDEFINED: [(u32, &str); 22] = predefined!(
    CF_TEXT,
    CF_BITMAP,
    CF_METAFILEPICT,
    CF_SYLK,
    CF_DIF,
    CF_TIFF,
    CF_OEMTEXT,
    CF_DIB,
    CF_PALETTE,
    CF_PENDATA,
    CF_RIFF,
    CF_WAVE,
    CF_UNICODETEXT,
    CF_ENHMETAFILE,
    CF_HDROP,
    CF_LOCALE,
    CF_DIBV5,
    CF_OWNERDISPLAY,
    CF_DSPTEXT,
    CF_DSPBITMAP,
    CF_DSPMETAFILEPICT,
    CF_DSPENHMETAFILE,
);

/// Formats whose data is a GDI handle, not `HGLOBAL` memory.
const GDI: [u32; 8] = [
    CF_BITMAP as u32,
    CF_PALETTE as u32,
    CF_METAFILEPICT as u32,
    CF_ENHMETAFILE as u32,
    CF_OWNERDISPLAY as u32,
    CF_DSPBITMAP as u32,
    CF_DSPMETAFILEPICT as u32,
    CF_DSPENHMETAFILE as u32,
];

pub(crate) struct Windows {
    sensitive: bool,
    html: u32,
    rtf: u32,
    png: u32,
    marker: u32,
}

impl Windows {
    pub(crate) fn new(options: &Options, _failure: Failure) -> Result<Windows> {
        if options.selection != Selection::Clipboard {
            return Err(Error::new(
                ErrorKind::Unsupported,
                format!("Windows has no {:?} selection", options.selection),
            ));
        }
        Ok(Windows {
            sensitive: options.sensitive,
            html: register("HTML Format")?,
            rtf: register("Rich Text Format")?,
            png: register("PNG")?,
            marker: register(MARKER)?,
        })
    }
}

impl Backend for Windows {
    fn formats(&self) -> Result<Vec<String>> {
        let _open = Open::new(ptr::null_mut())?;
        let mut names = Vec::new();
        let mut id = 0;
        loop {
            // SAFETY: the clipboard is open.
            id = unsafe { EnumClipboardFormats(id) };
            if id == 0 {
                return Ok(names);
            }
            names.extend(format_name(id));
        }
    }

    fn get(&self, kind: Kind<'_>) -> Result<Option<Vec<u8>>> {
        match kind {
            Kind::Text => Ok(read_one(CF_UNICODETEXT as u32)?.map(|text| data::decode_text(&text))),
            Kind::Html => Ok(read_one(self.html)?.map(|html| cf_html::decode(&html).into_bytes())),
            Kind::Rtf => read_one(self.rtf),
            Kind::Png => Ok(read_one(self.png)?.map(|png| data::trim_png(&png).to_vec())),
            Kind::Files => match read_one(CF_HDROP as u32)? {
                Some(drop) => Ok(data::uri_list(&data::dropfiles_paths(&drop, ansi_to_wide)?)),
                None => Ok(None),
            },
            Kind::Raw(name) => read_one(raw_id(name)?),
        }
    }

    fn get_image(&self) -> Result<Option<Image>> {
        // One open clipboard for every format, so that all come from one owner.
        // The DIBs are converted after it closes.
        let dibs = {
            let _open = Open::new(ptr::null_mut())?;
            if let Some(png) = copy(self.png)? {
                return Ok(Some(Image {
                    mime: mime::PNG,
                    data: data::trim_png(&png).to_vec(),
                }));
            }
            [copy(CF_DIBV5 as u32)?, copy(CF_DIB as u32)?]
        };
        // If the PNG converter supports neither DIB layout, return the DIB as
        // BMP. CF_DIB, read last, wins there: Windows makes it from CF_DIBV5,
        // and decoders handle its short header best.
        let (mut bitmap, mut error) = (None, None);
        for dib in dibs.into_iter().flatten() {
            match dib::to_png(&dib) {
                Ok(png) => {
                    return Ok(Some(Image {
                        mime: mime::PNG,
                        data: png,
                    }));
                }
                Err(e) if e.kind() == ErrorKind::Unsupported => bitmap = Some(dib),
                Err(e) => {
                    error.get_or_insert(e);
                }
            }
        }
        match (bitmap, error) {
            (Some(dib), _) => Ok(Some(Image {
                mime: mime::BMP,
                data: dib::to_bmp(&dib)?,
            })),
            (None, Some(error)) => Err(error),
            (None, None) => Ok(None),
        }
    }

    fn set(&self, items: &[(Kind<'_>, &[u8])]) -> Result<()> {
        let mut blocks: Vec<(u32, Cow<'_, [u8]>)> = Vec::with_capacity(items.len() + 2);
        for (kind, bytes) in items {
            let block = match kind {
                Kind::Text => (CF_UNICODETEXT as u32, data::encode_text(bytes)?.into()),
                Kind::Html => (
                    self.html,
                    cf_html::encode(&String::from_utf8_lossy(bytes))?.into(),
                ),
                Kind::Rtf => {
                    // Some RTF consumers require a terminal NUL, unlike the OS.
                    let mut rtf = Vec::with_capacity(bytes.len() + 1);
                    rtf.extend_from_slice(bytes);
                    rtf.push(0);
                    (self.rtf, Cow::Owned(rtf))
                }
                Kind::Png => {
                    // PNG first: readers take the first format that they know.
                    blocks.push((self.png, Cow::Borrowed(*bytes)));
                    (CF_DIBV5 as u32, dib::from_png(bytes)?.into())
                }
                Kind::Files => (CF_HDROP as u32, data::encode_dropfiles(bytes)?.into()),
                Kind::Raw(name) => (raw_id(name)?, Cow::Borrowed(*bytes)),
            };
            if blocks.iter().any(|(id, _)| *id == block.0) {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "two items map to the same clipboard format",
                ));
            }
            blocks.push(block);
        }
        if self.sensitive && !blocks.is_empty() && blocks.iter().all(|(id, _)| *id != self.marker) {
            blocks.push((self.marker, Cow::Borrowed(&[0; 4])));
        }
        let owner = Owner::new()?;
        // Declared after `owner`, so it drops first: CloseClipboard runs before DestroyWindow.
        let _open = Open::new(owner.0)?;
        // SAFETY: the clipboard is open.
        if unsafe { EmptyClipboard() } == 0 {
            return Err(os_error("EmptyClipboard"));
        }
        blocks.iter().try_for_each(|(id, block)| write(*id, block))
    }
}

/// An open clipboard, closed on drop.
struct Open;

impl Open {
    fn new(owner: HWND) -> Result<Open> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            // SAFETY: `owner` is null or a window that this thread created.
            if unsafe { OpenClipboard(owner) } != 0 {
                return Ok(Open);
            }
            let error = io::Error::last_os_error();
            if Instant::now() >= deadline {
                return Err(Error::new(
                    ErrorKind::Timeout,
                    format!("OpenClipboard: {error}"),
                ));
            }
            thread::sleep(RETRY);
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this thread opened the clipboard.
        unsafe { CloseClipboard() };
    }
}

/// A hidden message-only window that owns the clipboard during a write.
struct Owner(HWND);

impl Owner {
    fn new() -> Result<Owner> {
        let class = wide("STATIC");
        // SAFETY: `class` is a NUL-terminated predefined window class name.
        let window = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if window.is_null() {
            return Err(os_error("CreateWindowExW"));
        }
        Ok(Owner(window))
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // SAFETY: this thread created the window.
        unsafe { DestroyWindow(self.0) };
    }
}

fn read_one(id: u32) -> Result<Option<Vec<u8>>> {
    Ok(read_first(&[id])?.map(|(_, block)| block))
}

/// The first of these formats on the clipboard, and a copy of its memory block.
fn read_first(ids: &[u32]) -> Result<Option<(u32, Vec<u8>)>> {
    let _open = Open::new(ptr::null_mut())?;
    for &id in ids {
        if let Some(block) = copy(id)? {
            return Ok(Some((id, block)));
        }
    }
    Ok(None)
}

/// A copy of the memory block of one format. The caller holds the clipboard
/// open, and `id` is not a GDI handle format.
fn copy(id: u32) -> Result<Option<Vec<u8>>> {
    // SAFETY: the clipboard is open, and `id` is not a GDI handle format.
    let handle = unsafe { GetClipboardData(id) };
    if handle.is_null() {
        return Ok(None);
    }
    // SAFETY: `handle` is an `HGLOBAL` that the clipboard owns while it is open.
    let (size, memory) = unsafe { (GlobalSize(handle), GlobalLock(handle)) };
    if memory.is_null() {
        return Err(os_error("GlobalLock"));
    }
    // SAFETY: a locked block has at least `GlobalSize` readable bytes.
    let block = unsafe { std::slice::from_raw_parts(memory.cast::<u8>(), size) }.to_vec();
    // SAFETY: the block is locked.
    unsafe { GlobalUnlock(handle) };
    Ok(Some(block))
}

/// Puts a copy of `block` on the open clipboard.
fn write(id: u32, block: &[u8]) -> Result<()> {
    // A zero-byte block is discarded and cannot be locked.
    let block = if block.is_empty() { &[0] } else { block };
    // SAFETY: plain allocation.
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, block.len()) };
    if memory.is_null() {
        return Err(os_error("GlobalAlloc"));
    }
    // SAFETY: `memory` is a movable block that we own.
    let target = unsafe { GlobalLock(memory) };
    if target.is_null() {
        let error = os_error("GlobalLock");
        // SAFETY: we still own the block.
        unsafe { GlobalFree(memory) };
        return Err(error);
    }
    // SAFETY: the locked block has `block.len()` writable bytes.
    unsafe {
        ptr::copy_nonoverlapping(block.as_ptr(), target.cast::<u8>(), block.len());
        GlobalUnlock(memory);
    }
    // SAFETY: the clipboard is open and this thread's window owns it. On
    // success the system owns `memory`.
    if unsafe { SetClipboardData(id, memory) }.is_null() {
        let error = os_error("SetClipboardData");
        // SAFETY: SetClipboardData failed, so we still own the block.
        unsafe { GlobalFree(memory) };
        return Err(error);
    }
    Ok(())
}

/// The format ID of a raw format name.
fn raw_id(name: &str) -> Result<u32> {
    if name.contains('\0') {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "format name contains a NUL character",
        ));
    }
    let id = match PREDEFINED
        .iter()
        .find(|(_, n)| n.eq_ignore_ascii_case(name))
    {
        Some(&(id, _)) => id,
        None => register(name)?,
    };
    if GDI.contains(&id) {
        return Err(Error::new(
            ErrorKind::Unsupported,
            format!("format {name:?} holds a GDI handle"),
        ));
    }
    Ok(id)
}

fn register(name: &str) -> Result<u32> {
    let name = wide(name);
    // SAFETY: `name` is NUL-terminated.
    match unsafe { RegisterClipboardFormatW(name.as_ptr()) } {
        0 => Err(os_error("RegisterClipboardFormatW")),
        id => Ok(id),
    }
}

fn format_name(id: u32) -> Option<String> {
    if let Some(&(_, name)) = PREDEFINED.iter().find(|&&(known, _)| known == id) {
        return Some(name.to_owned());
    }
    // An atom name has at most 255 characters.
    let mut name = [0u16; 256];
    // SAFETY: the buffer holds `name.len()` characters.
    let len = unsafe { GetClipboardFormatNameW(id, name.as_mut_ptr(), name.len() as i32) };
    (len > 0).then(|| String::from_utf16_lossy(&name[..len as usize]))
}

/// Decodes text in the ANSI code page.
fn ansi_to_wide(ansi: &[u8]) -> Vec<u16> {
    let Ok(len) = i32::try_from(ansi.len()) else {
        return Vec::new();
    };
    // SAFETY: a null output buffer of size 0 asks only for the length.
    let needed = unsafe { MultiByteToWideChar(CP_ACP, 0, ansi.as_ptr(), len, ptr::null_mut(), 0) };
    let mut wide = vec![0; needed.max(0) as usize];
    // SAFETY: `wide` holds `needed` characters.
    let written =
        unsafe { MultiByteToWideChar(CP_ACP, 0, ansi.as_ptr(), len, wide.as_mut_ptr(), needed) };
    wide.truncate(written.max(0) as usize);
    wide
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn os_error(call: &str) -> Error {
    Error::new(
        ErrorKind::Os,
        format!("{call}: {}", io::Error::last_os_error()),
    )
}

/// Pure conversions between the crate's byte formats and Windows clipboard blocks.
mod data {
    use crate::codec::uri_list;
    use crate::error::{Error, ErrorKind, Result};

    /// The size of a `DROPFILES` header.
    const DROPFILES_SIZE: u32 = 20;

    /// UTF-8 text as NUL-terminated UTF-16LE with CRLF line ends.
    pub(super) fn encode_text(text: &[u8]) -> Result<Vec<u8>> {
        let text = String::from_utf8_lossy(text);
        if text.contains('\0') {
            return Err(invalid("text contains a NUL character"));
        }
        Ok(utf16le(&text.replace("\r\n", "\n").replace('\n', "\r\n")))
    }

    /// `CF_UNICODETEXT` data as UTF-8 with LF line ends. Stops at the first NUL.
    pub(super) fn decode_text(block: &[u8]) -> Vec<u8> {
        let units: Vec<u16> = units(block).take_while(|&unit| unit != 0).collect();
        String::from_utf16_lossy(&units)
            .replace("\r\n", "\n")
            .into_bytes()
    }

    /// PNG data without the memory padding after the `IEND` chunk.
    pub(super) fn trim_png(png: &[u8]) -> &[u8] {
        let mut at: usize = 8;
        while let Some(chunk) = png.get(at..at.saturating_add(8)) {
            let len = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as usize;
            let end = at.saturating_add(12).saturating_add(len);
            if &chunk[4..] == b"IEND" {
                return png.get(..end).unwrap_or(png);
            }
            at = end;
        }
        png
    }

    /// The paths in a `DROPFILES` block, as UTF-16. `ansi` decodes ANSI paths.
    pub(super) fn dropfiles_paths(
        block: &[u8],
        ansi: impl Fn(&[u8]) -> Vec<u16>,
    ) -> Result<Vec<Vec<u16>>> {
        let field = |at: usize| {
            block
                .get(at..at + 4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        };
        let malformed = || Error::new(ErrorKind::Os, "malformed DROPFILES data");
        let (Some(files), Some(wide)) = (field(0), field(16)) else {
            return Err(malformed());
        };
        let list = block.get(files as usize..).ok_or_else(malformed)?;
        Ok(if wide != 0 {
            let units: Vec<u16> = units(list).collect();
            units
                .split(|&unit| unit == 0)
                .take_while(|path| !path.is_empty())
                .map(<[u16]>::to_vec)
                .collect()
        } else {
            list.split(|&byte| byte == 0)
                .take_while(|path| !path.is_empty())
                .map(ansi)
                .collect()
        })
    }

    /// A `text/uri-list` of the paths that `uri_list` can encode, or `None` if no path remains.
    pub(super) fn uri_list(paths: &[Vec<u16>]) -> Option<Vec<u8>> {
        let uris: Vec<String> = paths
            .iter()
            .filter_map(|path| uri_list::windows_path_to_uri(path).ok())
            .collect();
        (!uris.is_empty()).then(|| uris.join("\r\n").into_bytes())
    }

    /// A wide `DROPFILES` block with the paths of a `text/uri-list`.
    pub(super) fn encode_dropfiles(list: &[u8]) -> Result<Vec<u8>> {
        let mut block = Vec::new();
        for field in [DROPFILES_SIZE, 0, 0, 0, 1] {
            block.extend(field.to_le_bytes());
        }
        for uri in String::from_utf8_lossy(list).lines() {
            if uri.is_empty() {
                continue;
            }
            let path = uri_list::uri_to_windows_path(uri)
                .ok_or_else(|| invalid("URI does not name a Windows file"))?;
            if path.contains('\0') {
                return Err(invalid("path contains a NUL character"));
            }
            block.extend(utf16le(&path));
        }
        block.extend([0, 0]);
        Ok(block)
    }

    /// NUL-terminated UTF-16LE.
    fn utf16le(text: &str) -> Vec<u8> {
        text.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    }

    fn units(bytes: &[u8]) -> impl Iterator<Item = u16> + '_ {
        bytes
            .as_chunks()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
    }

    fn invalid(message: &str) -> Error {
        Error::new(ErrorKind::InvalidInput, message)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn utf16(text: &str) -> Vec<u16> {
            text.encode_utf16().collect()
        }

        #[test]
        fn text_line_ends_and_terminator() {
            assert_eq!(
                encode_text("a\nb\r\nc".as_bytes()).unwrap(),
                utf16le("a\r\nb\r\nc")
            );
            assert_eq!(encode_text(b"").unwrap(), vec![0, 0]);
        }

        #[test]
        fn text_with_nul_is_invalid() {
            let error = encode_text(b"a\0b").unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput);
        }

        #[test]
        fn decode_text_stops_at_nul_or_block_end() {
            let mut block = utf16le("h\u{e9}\r\n\u{2713}");
            block.extend([b'x', 0, 0xAA]);
            assert_eq!(decode_text(&block), "h\u{e9}\n\u{2713}".as_bytes());
            assert_eq!(decode_text(&[b'a', 0, b'b', 0, b'c']), b"ab");
        }

        #[test]
        fn trim_png_cuts_padding_after_iend() {
            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            png.extend([0, 0, 0, 4]);
            png.extend(b"tESTIEND");
            png.extend([1, 2, 3, 4]);
            png.extend([0, 0, 0, 0]);
            png.extend(b"IEND");
            png.extend([5, 6, 7, 8]);
            let len = png.len();
            png.extend([0; 16]);
            assert_eq!(trim_png(&png).len(), len);
            assert_eq!(trim_png(&png[..len - 2]).len(), len - 2);
        }

        #[test]
        fn dropfiles_round_trip() {
            let list = b"file:///C:/a%20b.txt\r\nfile://server/share/d.txt";
            let block = encode_dropfiles(list).unwrap();
            let paths = dropfiles_paths(&block, |_| unreachable!()).unwrap();
            assert_eq!(
                paths,
                vec![utf16(r"C:\a b.txt"), utf16(r"\\server\share\d.txt")]
            );
            assert_eq!(uri_list(&paths).unwrap(), list);
        }

        #[test]
        fn dropfiles_path_with_nul_is_invalid() {
            let error = encode_dropfiles(b"file:///C:/a%00b").unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput);
        }

        #[test]
        fn dropfiles_ansi_list_ends_at_block_end() {
            let mut block = vec![24, 0, 0, 0];
            block.extend([0; 16]);
            block.extend([0xFF; 4]);
            block.extend(b"C:\\x\0C:\\y");
            let paths =
                dropfiles_paths(&block, |ansi| ansi.iter().map(|&b| b.into()).collect()).unwrap();
            assert_eq!(paths, vec![utf16(r"C:\x"), utf16(r"C:\y")]);
        }

        #[test]
        fn dropfiles_offset_outside_block_is_malformed() {
            let mut block = vec![21, 0, 0, 0];
            block.extend([0; 16]);
            let error = dropfiles_paths(&block, |_| Vec::new()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Os);
            let error = dropfiles_paths(&block[..19], |_| Vec::new()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Os);
        }

        #[test]
        fn uri_list_skips_paths_it_cannot_encode() {
            let paths = vec![vec![0xD800], utf16("relative"), utf16(r"C:\x")];
            assert_eq!(uri_list(&paths).unwrap(), b"file:///C:/x");
            assert_eq!(uri_list(&paths[..2]), None);
        }
    }
}

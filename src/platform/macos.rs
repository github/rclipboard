//! The macOS backend, on `NSPasteboard`.

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{ClassType, Message};
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardItem, NSPasteboardType,
    NSPasteboardTypeFileURL, NSPasteboardTypeHTML, NSPasteboardTypePNG, NSPasteboardTypeRTF,
    NSPasteboardTypeString, NSPasteboardTypeTIFF, NSPasteboardURLReadingFileURLsOnlyKey,
    NSPasteboardWriting,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSNumber, NSString, NSURL};

use super::{Backend, Failure, Kind, apple, mime};
use crate::codec::pixels::decode_png;
use crate::error::{Error, ErrorKind, Result};
use crate::{Image, Options};

const CONCEALED: &str = "org.nspasteboard.ConcealedType";

pub(crate) struct Macos {
    sensitive: bool,
}

impl Macos {
    pub(crate) fn new(options: &Options, _failure: Failure) -> Result<Macos> {
        apple::require_clipboard(options)?;
        Ok(Macos {
            sensitive: options.sensitive,
        })
    }
}

impl Backend for Macos {
    fn formats(&self) -> Result<Vec<String>> {
        apple::locked(|| {
            let types = NSPasteboard::generalPasteboard().types();
            Ok(types.map_or_else(Vec::new, |types| apple::names(&types)))
        })
    }

    fn get(&self, kind: Kind<'_>) -> Result<Option<Vec<u8>>> {
        apple::locked(|| {
            let pasteboard = NSPasteboard::generalPasteboard();
            Ok(match kind {
                Kind::Text => pasteboard
                    .stringForType(unsafe { NSPasteboardTypeString })
                    .map(|text| apple::string(&text).into_bytes()),
                Kind::Png => return png(&pasteboard),
                Kind::Files => files(&pasteboard),
                Kind::Html | Kind::Rtf | Kind::Raw(_) => pasteboard
                    .dataForType(&native_type(&kind))
                    .map(|data| data.to_vec()),
            })
        })
    }

    fn get_image(&self) -> Result<Option<Image>> {
        apple::locked(|| {
            let pasteboard = NSPasteboard::generalPasteboard();
            let gif = NSString::from_str("com.compuserve.gif");
            // AppKit can synthesize TIFF from GIF. Only explicitly offered
            // PNG or TIFF should take priority over the original GIF.
            if let Some(data) = pasteboard.dataForType(&gif)
                && !pasteboard.pasteboardItems().is_some_and(|items| {
                    items.iter().any(|item| {
                        let types = item.types();
                        types.containsObject(unsafe { NSPasteboardTypePNG })
                            || types.containsObject(unsafe { NSPasteboardTypeTIFF })
                    })
                })
            {
                return Ok(Some(Image {
                    mime: mime::GIF,
                    data: data.to_vec(),
                }));
            }
            Ok(png(&pasteboard)?.map(|data| Image {
                mime: mime::PNG,
                data,
            }))
        })
    }

    fn set(&self, items: &[(Kind<'_>, &[u8])]) -> Result<()> {
        let concealed = self.sensitive
            && !items
                .iter()
                .any(|(kind, _)| matches!(kind, Kind::Raw(CONCEALED)));
        apple::locked(|| {
            // The marker is in item 0, so it is published with the data.
            let objects = match items {
                [] => Vec::new(),
                [(Kind::Files, list)] => file_items(list, concealed)?,
                _ => vec![item(items, concealed)?],
            };
            let pasteboard = NSPasteboard::generalPasteboard();
            pasteboard.clearContents();
            if objects.is_empty() {
                return Ok(());
            }
            let objects: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = objects
                .into_iter()
                .map(ProtocolObject::from_retained)
                .collect();
            if !pasteboard.writeObjects(&NSArray::from_retained_slice(&objects)) {
                return Err(apple::os("NSPasteboard writeObjects failed"));
            }
            // AppKit sends every item after the first lazily, and they are lost
            // if the process exits first. Reading `types` sends them now.
            let _ = pasteboard.types();
            Ok(())
        })
    }
}

fn native_type(kind: &Kind<'_>) -> Retained<NSPasteboardType> {
    match kind {
        Kind::Text => unsafe { NSPasteboardTypeString }.retain(),
        Kind::Html => unsafe { NSPasteboardTypeHTML }.retain(),
        Kind::Rtf => unsafe { NSPasteboardTypeRTF }.retain(),
        Kind::Png => unsafe { NSPasteboardTypePNG }.retain(),
        Kind::Files => unsafe { NSPasteboardTypeFileURL }.retain(),
        Kind::Raw(name) => NSString::from_str(name),
    }
}

/// One pasteboard item that holds every value.
fn item(items: &[(Kind<'_>, &[u8])], concealed: bool) -> Result<Retained<NSPasteboardItem>> {
    // `NSPasteboardItem` logs to fd 2 when it rejects a type, so check first.
    if items
        .iter()
        .any(|(kind, _)| matches!(kind, Kind::Raw(name) if !is_uti(name)))
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "a raw format name is not a UTI",
        ));
    }
    let item = NSPasteboardItem::new();
    let marker = concealed.then_some((Kind::Raw(CONCEALED), &[][..]));
    for (kind, bytes) in items.iter().chain(marker.as_ref()) {
        let written = match kind {
            Kind::Text => item.setString_forType(&apple::ns_string(bytes), &native_type(kind)),
            // TIFF too, for apps that do not read PNG. The png crate checks
            // the data first, because AppKit can log about invalid images.
            Kind::Png => {
                decode_png(bytes)?;
                let tiff = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(bytes))
                    .and_then(|image| image.TIFFRepresentation())
                    .ok_or_else(|| apple::os("cannot convert the PNG image to TIFF"))?;
                item.setData_forType(&NSData::with_bytes(bytes), &native_type(kind))
                    && item.setData_forType(&tiff, unsafe { NSPasteboardTypeTIFF })
            }
            _ => item.setData_forType(&NSData::with_bytes(bytes), &native_type(kind)),
        };
        if !written {
            return Err(apple::os("NSPasteboardItem rejected a value"));
        }
    }
    Ok(item)
}

/// The UTI form `NSPasteboardItem` accepts, found by probing AppKit: two or
/// more dot-separated labels of ASCII letters, digits and inner `-`.
fn is_uti(name: &str) -> bool {
    let mut labels = name.split('.');
    let valid = |label: &str| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    labels.clone().count() >= 2 && labels.all(valid)
}

/// One `public.file-url` item for each URI, with the marker in item 0.
fn file_items(list: &[u8], concealed: bool) -> Result<Vec<Retained<NSPasteboardItem>>> {
    let mut items = Vec::new();
    for uri in list
        .split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter(|line| !line.is_empty())
    {
        let url = NSURL::URLWithString(&apple::ns_string(uri))
            .and_then(|url| url.absoluteString())
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "invalid file URL"))?;
        let item = NSPasteboardItem::new();
        let mut written = item.setString_forType(&url, unsafe { NSPasteboardTypeFileURL });
        if concealed && items.is_empty() {
            written &= item.setData_forType(&NSData::new(), &NSString::from_str(CONCEALED));
        }
        if !written {
            return Err(apple::os("NSPasteboardItem rejected a value"));
        }
        items.push(item);
    }
    Ok(items)
}

fn png(pasteboard: &NSPasteboard) -> Result<Option<Vec<u8>>> {
    if let Some(png) = pasteboard.dataForType(unsafe { NSPasteboardTypePNG }) {
        return Ok(Some(png.to_vec()));
    }
    let Some(tiff) = pasteboard.dataForType(unsafe { NSPasteboardTypeTIFF }) else {
        return Ok(None);
    };
    NSBitmapImageRep::imageRepWithData(&tiff)
        .and_then(|image| unsafe {
            image.representationUsingType_properties(
                NSBitmapImageFileType::PNG,
                &NSDictionary::new(),
            )
        })
        .map(|png| Some(png.to_vec()))
        .ok_or_else(|| apple::os("cannot convert the TIFF image to PNG"))
}

/// The file URLs on the pasteboard as a `text/uri-list`.
fn files(pasteboard: &NSPasteboard) -> Option<Vec<u8>> {
    let classes = NSArray::from_slice(&[NSURL::class()]);
    let yes = NSNumber::numberWithBool(true);
    let options = NSDictionary::from_slices(
        &[unsafe { NSPasteboardURLReadingFileURLsOnlyKey }],
        &[&*yes as &AnyObject],
    );
    let urls = unsafe { pasteboard.readObjectsForClasses_options(&classes, Some(&options)) }?;
    let lines: Vec<String> = urls
        .iter()
        .filter_map(|url| url.downcast::<NSURL>().ok())
        // Finder can give file reference URLs (`file:///.file/id=…`).
        .filter_map(|url| url.filePathURL()?.absoluteString())
        .map(|uri| apple::string(&uri))
        .collect();
    Some(lines.join("\r\n").into_bytes())
}

#[cfg(test)]
mod tests {
    /// Each case matches what `NSPasteboardItem setData:forType:` did on macOS.
    #[test]
    fn is_uti_matches_appkit() {
        for name in [
            "foo.bar",
            "com.example.x",
            "public.html",
            "x-y.z",
            "COM.EXAMPLE.X",
            "1.2",
            "a.b.c.d",
        ] {
            assert!(super::is_uti(name), "{name}");
        }
        for name in [
            "",
            "foo",
            "a.b c",
            "text/plain",
            "com.ex_ample.x",
            "a..b",
            ".a",
            "a.",
            "NSStringPboardType",
            "com.é.x",
            "a.-b",
            "-a.b",
            "a.b-",
            "a.b\0",
            "com.example.x+y",
        ] {
            assert!(!super::is_uti(name), "{name}");
        }
    }
}

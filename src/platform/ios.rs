//! The iOS backend, on `UIPasteboard`.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSArray, NSData, NSDictionary, NSMutableDictionary, NSNumber, NSString};
use objc2_ui_kit::{UIPasteboard, UIPasteboardOptionLocalOnly};

use super::{Backend, Failure, Kind, apple, mime};
use crate::error::{Error, ErrorKind, Result};
use crate::{Image, Options};

/// Image types in the order that `get_image` prefers, each with its MIME type.
const IMAGES: [(&str, &str); 4] = [
    ("public.png", mime::PNG),
    ("public.jpeg", mime::JPEG),
    ("public.tiff", mime::TIFF),
    ("com.compuserve.gif", mime::GIF),
];

pub(crate) struct Ios {
    sensitive: bool,
}

impl Ios {
    pub(crate) fn new(options: &Options, _failure: Failure) -> Result<Ios> {
        apple::require_clipboard(options)?;
        Ok(Ios {
            sensitive: options.sensitive,
        })
    }
}

impl Backend for Ios {
    fn formats(&self) -> Result<Vec<String>> {
        apple::locked(|| {
            let types = unsafe { UIPasteboard::generalPasteboard().pasteboardTypes() };
            Ok(apple::names(&types))
        })
    }

    fn get(&self, kind: Kind<'_>) -> Result<Option<Vec<u8>>> {
        apple::locked(|| {
            let pasteboard = UIPasteboard::generalPasteboard();
            Ok(match kind {
                Kind::Text => {
                    unsafe { pasteboard.string() }.map(|text| apple::string(&text).into_bytes())
                }
                _ => pasteboard
                    .dataForPasteboardType(&*native_type(&kind)?)
                    .map(|data| data.to_vec()),
            })
        })
    }

    fn get_image(&self) -> Result<Option<Image>> {
        for (name, mime) in IMAGES {
            if let Some(data) = self.get(Kind::Raw(name))? {
                return Ok(Some(Image { mime, data }));
            }
        }
        Ok(None)
    }

    fn set(&self, items: &[(Kind<'_>, &[u8])]) -> Result<()> {
        apple::locked(|| {
            let item = NSMutableDictionary::<NSString, AnyObject>::new();
            for (kind, bytes) in items {
                let name = native_type(kind)?;
                match kind {
                    Kind::Text | Kind::Html => item.insert(&*name, &apple::ns_string(bytes)),
                    _ => item.insert(&*name, &NSData::with_bytes(bytes)),
                }
            }
            let pasteboard = UIPasteboard::generalPasteboard();
            if items.is_empty() {
                unsafe { pasteboard.setItems(&NSArray::new()) };
                return Ok(());
            }
            let item: &NSDictionary<NSString, AnyObject> = &item;
            let new_items = NSArray::from_slice(&[item]);
            if self.sensitive {
                let yes = NSNumber::numberWithBool(true);
                let options = NSDictionary::from_slices(
                    &[unsafe { UIPasteboardOptionLocalOnly }],
                    &[&*yes as &AnyObject],
                );
                unsafe { pasteboard.setItems_options(&new_items, &options) };
            } else {
                unsafe { pasteboard.setItems(&new_items) };
            }
            Ok(())
        })
    }
}

fn native_type(kind: &Kind<'_>) -> Result<Retained<NSString>> {
    Ok(NSString::from_str(match kind {
        Kind::Text => "public.utf8-plain-text",
        Kind::Html => "public.html",
        Kind::Rtf => "public.rtf",
        Kind::Png => "public.png",
        Kind::Files => {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "iOS has no file paths on the pasteboard",
            ));
        }
        Kind::Raw(name) => name,
    }))
}

//! Shared helpers for the macOS and iOS backends.

use std::panic::AssertUnwindSafe;
use std::ptr::NonNull;
use std::sync::Mutex;

use objc2::exception;
use objc2::rc::{Retained, autoreleasepool};
use objc2_foundation::{NSArray, NSException, NSRange, NSString};

use crate::error::{Error, ErrorKind, Result};
use crate::{Options, Selection};

static LOCK: Mutex<()> = Mutex::new(());

/// Runs one pasteboard call under the process-wide lock, inside an
/// autorelease pool, and maps an Objective-C exception to `Os`.
pub(super) fn locked<R>(call: impl FnOnce() -> Result<R>) -> Result<R> {
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    autoreleasepool(|_| {
        exception::catch(AssertUnwindSafe(call)).unwrap_or_else(|exception| {
            // Not `Display`: it reads `reason` through `UTF8String`, which can be NULL.
            let reason = exception
                .as_deref()
                .and_then(|exception| exception.downcast_ref::<NSException>())
                .and_then(|exception| exception.reason());
            Err(os(reason.map_or_else(
                || "Objective-C exception".to_owned(),
                |reason| string(&reason),
            )))
        })
    })
}

/// Returns `Unsupported` for every selection except `Clipboard`.
pub(super) fn require_clipboard(options: &Options) -> Result<()> {
    if options.selection == Selection::Clipboard {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::Unsupported,
            format!("{:?} selection", options.selection),
        ))
    }
}

pub(super) fn os(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Os, message)
}

/// The backends pass UTF-8 text, so no character is replaced.
pub(super) fn ns_string(utf8: &[u8]) -> Retained<NSString> {
    NSString::from_str(&String::from_utf8_lossy(utf8))
}

/// Copies the UTF-16 units and replaces a lone surrogate with U+FFFD.
/// `NSString`'s `Display` goes through `UTF8String`, which is NULL then.
pub(super) fn string(text: &NSString) -> String {
    let len = text.length();
    let mut units = vec![0u16; len];
    if len > 0 {
        // SAFETY: `units` holds `len` elements, and the range covers the whole string.
        unsafe {
            text.getCharacters_range(
                NonNull::new_unchecked(units.as_mut_ptr()),
                NSRange::new(0, len),
            )
        };
    }
    String::from_utf16_lossy(&units)
}

pub(super) fn names(types: &NSArray<NSString>) -> Vec<String> {
    types.iter().map(|name| string(&name)).collect()
}

#[cfg(test)]
mod tests {
    use std::ptr::NonNull;

    use objc2::rc::Retained;
    use objc2::{AnyThread, exception};
    use objc2_foundation::{NSException, NSString};

    fn lone_surrogate() -> Retained<NSString> {
        let mut units = [0x61, 0xD800, 0x62];
        unsafe {
            NSString::initWithCharacters_length(
                NSString::alloc(),
                NonNull::new(units.as_mut_ptr()).unwrap(),
                units.len(),
            )
        }
    }

    #[test]
    fn string_replaces_a_lone_surrogate() {
        assert_eq!(super::string(&lone_surrogate()), "a\u{FFFD}b");
        assert_eq!(super::string(&NSString::new()), "");
    }

    #[test]
    fn exception_reason_with_a_lone_surrogate() {
        let exception = unsafe {
            NSException::exceptionWithName_reason_userInfo(
                &NSString::from_str("Test"),
                Some(&lone_surrogate()),
                None,
            )
        };
        let error =
            super::locked::<()>(|| exception::throw(NSException::into_exception(exception)))
                .unwrap_err();
        assert_eq!(error.to_string(), super::os("a\u{FFFD}b").to_string());
    }
}

//! Linux and BSD: try Wayland, then X11.

use std::env;
use std::sync::Arc;

use super::wayland::Wayland;
use super::x11::X11;
use super::{Backend, Failure};
use crate::Options;
use crate::error::{Error, ErrorKind, Result};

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

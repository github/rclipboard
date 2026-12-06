//! The Windows backend. A stub until its lane implements it.

use super::{Backend, Failure, Kind};
use crate::error::{Error, ErrorKind, Result};
use crate::{Options, Selection};

pub(crate) struct Windows {
    #[allow(dead_code)]
    selection: Selection,
    #[allow(dead_code)]
    sensitive: bool,
}

impl Windows {
    pub(crate) fn new(options: &Options, _failure: Failure) -> Result<Windows> {
        Ok(Windows {
            selection: options.selection,
            sensitive: options.sensitive,
        })
    }
}

impl Backend for Windows {
    fn formats(&self) -> Result<Vec<String>> {
        Err(unsupported(None))
    }

    fn get(&self, kind: Kind<'_>) -> Result<Option<Vec<u8>>> {
        Err(unsupported(Some(&kind)))
    }

    fn set(&self, items: &[(Kind<'_>, &[u8])]) -> Result<()> {
        Err(unsupported(items.first().map(|(kind, _)| kind)))
    }
}

fn unsupported(kind: Option<&Kind<'_>>) -> Error {
    let message = match kind {
        Some(Kind::Raw(name)) => format!("Windows backend: format {name:?} is not implemented"),
        _ => "Windows backend is not implemented".to_owned(),
    };
    Error::new(ErrorKind::Unsupported, message)
}

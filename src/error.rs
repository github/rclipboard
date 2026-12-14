use std::fmt;

/// A clipboard error. Opaque, so later versions can add details without a breaking change.
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
    message: String,
}

/// The category of an [`Error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// No clipboard is reachable (for example, no display server).
    NoBackend,
    /// This platform or backend cannot do this operation.
    Unsupported,
    /// The operation did not finish in time.
    Timeout,
    /// The caller gave a value that the platform cannot store.
    InvalidInput,
    /// The OS or another clipboard client reported an error.
    Os,
    /// The X11 or Wayland connection of this [`Clipboard`](crate::Clipboard)
    /// failed, or its event thread stopped. The `Clipboard` does not recover:
    /// each later call returns this error, unless it first rejects its input
    /// with `InvalidInput`. Create a new `Clipboard`.
    Disconnected,
}

/// The result type of every clipboard operation.
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<String>) -> Error {
        Error {
            kind,
            message: message.into(),
        }
    }

    /// The category of this error.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }
}

impl std::error::Error for Error {}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            ErrorKind::NoBackend => "no clipboard backend",
            ErrorKind::Unsupported => "unsupported",
            ErrorKind::Timeout => "timed out",
            ErrorKind::InvalidInput => "invalid input",
            ErrorKind::Os => "OS error",
            ErrorKind::Disconnected => "disconnected",
        };
        if self.message.is_empty() {
            f.write_str(kind)
        } else {
            write!(f, "{kind}: {}", self.message)
        }
    }
}

use std::{fmt, io};

#[derive(Debug)]
pub enum Error {
    MemoryMapError(),
    SourceError(),
    CommandError(),
    BufferTooSmall(),
    IoError(io::Error),
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::IoError(value)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::MemoryMapError() => write!(f, "memory map access failed"),
            Error::SourceError() => write!(f, "source read failed"),
            Error::CommandError() => write!(f, "invalid DCS-BIOS command"),
            Error::BufferTooSmall() => write!(f, "output buffer is too small"),
            Error::IoError(error) => write!(f, "I/O error: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::IoError(error) => Some(error),
            Error::MemoryMapError()
            | Error::SourceError()
            | Error::CommandError()
            | Error::BufferTooSmall() => None,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn error_display_is_stable_and_exposes_io_source() {
        assert_eq!(
            Error::CommandError().to_string(),
            "invalid DCS-BIOS command"
        );
        assert_eq!(
            Error::MemoryMapError().to_string(),
            "memory map access failed"
        );
        assert_eq!(Error::SourceError().to_string(), "source read failed");
        assert_eq!(
            Error::BufferTooSmall().to_string(),
            "output buffer is too small"
        );

        let io_error = Error::IoError(io::Error::other("boom"));
        assert!(io_error.to_string().contains("boom"));
        assert!(std::error::Error::source(&io_error).is_some());
        assert!(std::error::Error::source(&Error::SourceError()).is_none());
    }
}

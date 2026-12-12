//! Engine error type.

use core::fmt;

/// Every fallible engine operation returns this error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GfxError {
    /// The configuration is internally inconsistent or unsupported.
    InvalidConfig(&'static str),
    /// A fixed-capacity pool/arena could not satisfy an allocation.
    OutOfMemory,
    /// An allocation would breach the hard memory cap.
    BudgetExceeded { requested: usize, cap: usize },
    /// The native window/surface went away (usually `surfaceDestroyed`).
    SurfaceLost,
    /// A transient failure the caller may retry on a later frame
    /// (e.g. the window is still configuring). Distinct from
    /// `SurfaceLost`: the surface is NOT lost and must not be
    /// treated as permanently gone (bridge-review S7).
    Transient,
    /// A frame was presented twice or a frame was dropped incorrectly.
    FrameInProgress,
    /// A requested feature is unavailable on this build/target.
    Unsupported(&'static str),
    /// I/O failure, carrying a short description.
    Io(String),
    /// Anything else, carrying a short description.
    Other(String),
}

impl fmt::Display for GfxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(s) => write!(f, "invalid config: {s}"),
            Self::OutOfMemory => f.write_str("out of memory"),
            Self::BudgetExceeded { requested, cap } => {
                write!(f, "budget exceeded: requested {requested} bytes, cap {cap}")
            }
            Self::SurfaceLost => f.write_str("surface lost"),
            Self::Transient => f.write_str("transient failure (retry next frame)"),
            Self::FrameInProgress => f.write_str("frame already in progress"),
            Self::Unsupported(s) => write!(f, "unsupported: {s}"),
            Self::Io(s) => write!(f, "io error: {s}"),
            Self::Other(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for GfxError {}

impl From<std::io::Error> for GfxError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// Convenience result alias.
pub type Result<T> = core::result::Result<T, GfxError>;

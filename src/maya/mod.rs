//! Document sessions for the Maya PDF API.
//!
//! Maya geometry uses display space: points relative to the effective CropBox,
//! with the origin at the displayed top left, x increasing right, y increasing
//! down, and page rotation applied. This is the space of PyMuPDF's page.rect.
//! PyMuPDF rawdict coordinates are unrotated and need its page rotation matrix
//! before comparison on rotated pages. Explicit user-space accessors document
//! their coordinate system separately.

pub mod geometry;
pub mod cmap;
pub mod glyphs;
pub mod layout;
mod redact;
mod replace;
pub(crate) mod standard_fonts;
pub mod session;
pub mod stream;
pub mod trace;

pub use crate::redaction::font_scrub::{FontScrubFlag, RemovalReport};
pub use replace::{FontChoice, Replacement, ReplacementEntry, ReplacementKind, ReplacementReport};
pub use session::MayaDocument;

/// Version of the Maya-specific API.
pub const MAYA_API_VERSION: &str = "1";

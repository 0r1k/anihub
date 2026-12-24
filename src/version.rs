//! The version of anihub as users see it: MAJOR.MINOR ("8.4"), in the tag, the window title and `anihub version`.

pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION_MAJOR"), ".", env!("CARGO_PKG_VERSION_MINOR"));

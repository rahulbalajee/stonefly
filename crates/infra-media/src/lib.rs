//! Manifest reading for the probe agent: bytes in, the domain's format-neutral observations out.
//!
//! [`ManifestReader`] is the port; [`reader_for`] picks the reader of a [`ManifestFormat`].
//! HLS lives in [`hls`]. DASH joins in Phase 6 as a second reader, with the checks and the state
//! machine unchanged.

pub mod hls;
mod reader;

pub use reader::{
    HlsReader, LadderEntry, LadderView, Manifest, ManifestFormat, ManifestReader, ManifestView,
    RenditionView, SegmentLink, Unreadable, reader_for,
};

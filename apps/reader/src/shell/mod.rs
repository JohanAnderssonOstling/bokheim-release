//! Mechanics every reader surface needs, written once.
//!
//! EPUB and PDF differ in how they present a book, but share persistence,
//! annotation sessions and chrome mechanics. Those parts live here so a fix
//! lands in one reader instead of three.

pub(crate) mod annotations;
pub(crate) mod chrome;
pub(crate) mod context_sheet;
pub(crate) mod history;
pub(crate) mod input;
pub(crate) mod layout;
pub(crate) mod lookups;
pub(crate) mod reader;
pub(crate) mod reading_ruler;
mod screenshot;
pub(crate) mod sidebar;
mod source;
#[cfg(all(feature = "native-tts", not(feature = "kobo"), not(target_arch = "wasm32")))]
pub(crate) mod tts;

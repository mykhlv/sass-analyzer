//! Sass in the `<style>` blocks of a host document (Vue, Svelte, Astro).
//!
//! A block is a document of its own whose text is a verbatim slice of the host:
//! [`scan`] finds the slices, [`key`] names them, and [`origin`] maps positions
//! between a slice and its host.

pub(crate) mod dialect;
pub(crate) mod key;
pub(crate) mod origin;
pub(crate) mod scan;

pub(crate) use dialect::{HostDialect, dialect_for};
pub(crate) use key::{block_key, is_block_key};
pub(crate) use origin::Origin;
pub(crate) use scan::{StyleLang, StyleTag, scan};

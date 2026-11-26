//! Sass in the `<style>` blocks of a host document (Vue, Svelte, Astro).
//!
//! A block is a document of its own whose text is a verbatim slice of the host:
//! [`scan`] finds the slices, [`key`] names them, and [`origin`] maps positions
//! between a slice and its host. [`host`] keeps the blocks of each open host in
//! step with its edits and parses those of a host on disk, and [`boundary`]
//! rewrites requests and answers so that the rest of the server sees only blocks
//! and a client sees only hosts.

pub(crate) mod boundary;
pub(crate) mod dialect;
pub(crate) mod host;
pub(crate) mod key;
pub(crate) mod origin;
pub(crate) mod scan;

pub(crate) use dialect::{HostDialect, dialect_for, dialect_for_path};
pub(crate) use host::{HostEntry, HostIndex, reconcile};

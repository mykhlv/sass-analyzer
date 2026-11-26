//! The parts of the server that its integration tests drive directly. The server
//! itself is the `sass-lsp` binary; nothing here is a stable API.

mod syntax;

mod embedded {
    #[path = "dialect.rs"]
    pub mod dialect;
    #[path = "scan.rs"]
    pub mod scan;
}

#[doc(hidden)]
pub mod test_support {
    pub use crate::embedded::{dialect, scan};
    pub use crate::syntax::Syntax;
}

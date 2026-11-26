use std::path::Path;

use sass_parser::syntax::GreenNode;
use sass_parser::text_range::TextRange;
use tower_lsp_server::ls_types::Uri;

/// Which of the two Sass syntaxes a document is written in. Decided once, where the
/// document enters the server, and stored with it: a file's extension tells it, but
/// not every document is a file of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Syntax {
    Scss,
    Sass,
}

impl Syntax {
    #[allow(
        clippy::case_sensitive_file_extension_comparisons,
        reason = "matches the file system on Linux, and how the workspace collects files"
    )]
    pub fn from_uri(uri: &Uri) -> Self {
        // Only the path names the file: a query or a fragment may follow it.
        let s = uri.as_str();
        let path_end = s.find(['?', '#']).unwrap_or(s.len());
        if s[..path_end].ends_with(".sass") {
            Self::Sass
        } else {
            Self::Scss
        }
    }

    pub fn from_path(path: &Path) -> Self {
        if path.extension().is_some_and(|ext| ext == "sass") {
            Self::Sass
        } else {
            Self::Scss
        }
    }

    pub fn is_indented(self) -> bool {
        self == Self::Sass
    }

    pub fn parse(self, text: &str) -> (GreenNode, Vec<(String, TextRange)>) {
        match self {
            Self::Scss => sass_parser::parse_scss(text),
            Self::Sass => sass_parser::parse_sass(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_uri_follows_the_extension() {
        let syntax = |uri: &str| Syntax::from_uri(&uri.parse().unwrap());
        assert_eq!(syntax("file:///a/_b.sass"), Syntax::Sass);
        assert_eq!(syntax("file:///a/b.sass?v=1#frag"), Syntax::Sass);
        assert_eq!(syntax("file:///a/b.scss"), Syntax::Scss);
        assert_eq!(syntax("file:///a/b.css"), Syntax::Scss);
        assert_eq!(syntax("file:///a/b"), Syntax::Scss);
    }

    #[test]
    fn from_path_follows_the_extension() {
        assert_eq!(Syntax::from_path(Path::new("/a/_b.sass")), Syntax::Sass);
        assert_eq!(Syntax::from_path(Path::new("/a/b.scss")), Syntax::Scss);
        assert_eq!(Syntax::from_path(Path::new("/a/b")), Syntax::Scss);
    }

    #[test]
    fn parse_uses_the_matching_parser() {
        let source = ".btn\n  color: red\n";
        assert!(Syntax::Sass.parse(source).1.is_empty());
        assert!(!Syntax::Scss.parse(source).1.is_empty());
    }
}

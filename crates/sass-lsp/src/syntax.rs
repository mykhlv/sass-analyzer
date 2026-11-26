use std::path::Path;

use sass_parser::syntax::GreenNode;
use sass_parser::text_range::TextRange;
use tower_lsp_server::ls_types::Uri;

/// Which of the two Sass syntaxes a document is written in. Decided once, where the
/// document enters the server, and stored with it: a file's extension tells it, but
/// not every document is a file of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Syntax {
    Scss,
    Sass,
}

impl Syntax {
    pub(crate) fn from_uri(uri: &Uri) -> Self {
        if crate::worker::is_sass_file(uri) {
            Self::Sass
        } else {
            Self::Scss
        }
    }

    pub(crate) fn from_path(path: &Path) -> Self {
        if path.extension().is_some_and(|ext| ext == "sass") {
            Self::Sass
        } else {
            Self::Scss
        }
    }

    pub(crate) fn is_indented(self) -> bool {
        self == Self::Sass
    }

    pub(crate) fn parse(self, text: &str) -> (GreenNode, Vec<(String, TextRange)>) {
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

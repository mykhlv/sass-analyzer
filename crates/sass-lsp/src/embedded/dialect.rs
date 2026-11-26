use std::path::Path;

use tower_lsp_server::ls_types::Uri;

/// What tells one host format from another, as far as its style blocks go.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HostDialect {
    /// File extensions, with their dot.
    pub extensions: &'static [&'static str],
    pub language_ids: &'static [&'static str],
    /// Whether the document may open with a `---` fenced script.
    pub has_frontmatter: bool,
    /// Attributes that name the language as a MIME type (`type="text/scss"`),
    /// read when the tag has no `lang`.
    pub extra_lang_attrs: &'static [&'static str],
    /// Attributes that tell the host's compiler to leave a tag as it is written,
    /// so that whatever its `lang` says, no Sass compiler reads its content.
    pub raw_attrs: &'static [&'static str],
    /// Functions the host's compiler resolves, which Sass passes through as plain
    /// CSS functions and which are therefore no undefined Sass functions.
    pub host_functions: &'static [&'static str],
}

pub(crate) static VUE: HostDialect = HostDialect {
    extensions: &[".vue"],
    language_ids: &["vue"],
    has_frontmatter: false,
    extra_lang_attrs: &[],
    raw_attrs: &[],
    host_functions: &["v-bind"],
};

pub(crate) static SVELTE: HostDialect = HostDialect {
    extensions: &[".svelte"],
    language_ids: &["svelte"],
    has_frontmatter: false,
    extra_lang_attrs: &["type"],
    raw_attrs: &[],
    host_functions: &[],
};

pub(crate) static ASTRO: HostDialect = HostDialect {
    extensions: &[".astro"],
    language_ids: &["astro"],
    has_frontmatter: true,
    extra_lang_attrs: &[],
    raw_attrs: &["is:inline"],
    host_functions: &[],
};

static DIALECTS: [&HostDialect; 3] = [&VUE, &SVELTE, &ASTRO];

/// The dialect of a host document, by its extension or, failing that (an untitled
/// document), by the language the editor opened it as. `None` for any other
/// document, a stylesheet included.
pub(crate) fn dialect_for(uri: &Uri, language_id: Option<&str>) -> Option<&'static HostDialect> {
    let s = uri.as_str();
    let path = &s[..s.find(['?', '#']).unwrap_or(s.len())];
    DIALECTS
        .iter()
        .find(|d| d.extensions.iter().any(|ext| path.ends_with(ext)))
        .or_else(|| {
            let id = language_id?;
            DIALECTS.iter().find(|d| d.language_ids.contains(&id))
        })
        .copied()
}

/// The dialect of a host file on disk, by its extension.
pub(crate) fn dialect_for_path(path: &Path) -> Option<&'static HostDialect> {
    let extension = path.extension()?.to_str()?;
    DIALECTS
        .iter()
        .find(|d| {
            d.extensions
                .iter()
                .any(|ext| ext.strip_prefix('.') == Some(extension))
        })
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialect(uri: &str, language_id: Option<&str>) -> Option<&'static HostDialect> {
        dialect_for(&uri.parse().unwrap(), language_id)
    }

    #[test]
    fn by_extension() {
        assert_eq!(dialect("file:///a/App.vue", None), Some(&VUE));
        assert_eq!(dialect("file:///a/App.svelte", None), Some(&SVELTE));
        assert_eq!(dialect("file:///a/index.astro", None), Some(&ASTRO));
    }

    #[test]
    fn extension_ends_the_path_not_the_uri() {
        assert_eq!(
            dialect("file:///a/App.vue?type=style#style-0", None),
            Some(&VUE)
        );
        assert_eq!(dialect("file:///a/b.scss?from=App.vue", None), None);
        assert_eq!(dialect("file:///a/App.vue/b.scss", None), None);
        assert_eq!(dialect("file:///a/vue", None), None);
    }

    #[test]
    fn by_language_id_when_the_extension_tells_nothing() {
        assert_eq!(dialect("untitled:Untitled-1", Some("vue")), Some(&VUE));
        assert_eq!(
            dialect("untitled:Untitled-1", Some("svelte")),
            Some(&SVELTE)
        );
        assert_eq!(dialect("untitled:Untitled-1", Some("astro")), Some(&ASTRO));
        assert_eq!(dialect("untitled:Untitled-1", Some("scss")), None);
        assert_eq!(dialect("untitled:Untitled-1", None), None);
    }

    #[test]
    fn by_the_extension_of_a_path() {
        let dialect = |path: &str| dialect_for_path(Path::new(path));
        assert_eq!(dialect("/a/App.vue"), Some(&VUE));
        assert_eq!(dialect("/a/App.svelte"), Some(&SVELTE));
        assert_eq!(dialect("/a/index.astro"), Some(&ASTRO));
        assert_eq!(dialect("/a/b.scss"), None);
        assert_eq!(dialect("/a/vue"), None);
        assert_eq!(dialect("/a/.vue"), None);
    }

    #[test]
    fn extension_wins_over_language_id() {
        assert_eq!(dialect("file:///a/App.vue", Some("astro")), Some(&VUE));
    }

    #[test]
    fn stylesheets_are_no_hosts() {
        assert_eq!(dialect("file:///a/b.scss", Some("scss")), None);
        assert_eq!(dialect("file:///a/b.sass", Some("sass")), None);
    }
}

//! The style blocks of each host document, and how those of an open one follow
//! its edits.

use std::path::Path;
use std::sync::Arc;

use dashmap::DashMap;
use sass_parser::line_index::LineIndex;
use sass_parser::syntax::SyntaxNode;
use sass_parser::text_range::TextSize;
use tower_lsp_server::ls_types::{Diagnostic, Position, Range, Uri};

use super::dialect::HostDialect;
use super::key::block_key;
use super::origin::Origin;
use super::scan::scan;
use crate::DocumentState;
use crate::symbols;
use crate::syntax::Syntax;
use crate::worker;
use crate::workspace;

#[derive(Clone)]
pub(crate) struct HostEntry {
    /// `None` for a host indexed from disk rather than opened.
    pub version: Option<i32>,
    pub dialect: &'static HostDialect,
    /// The Sass blocks, in the order they stand in the host.
    pub blocks: Vec<BlockSlot>,
    pub src_links: Vec<SrcLink>,
}

#[derive(Clone)]
pub(crate) struct BlockSlot {
    pub key: Uri,
    pub origin: Origin,
    /// Where the block's text ends, in the host.
    pub end: Position,
    pub syntax: Syntax,
    /// The block's diagnostics, in its own positions, kept so that a block that
    /// only moved is published again without being checked again. `None` until
    /// the block has been indexed and checked.
    pub diagnostics: Option<Vec<Diagnostic>>,
}

/// A `<style src="…">`, which holds no styles of its own.
#[derive(Clone)]
pub(crate) struct SrcLink {
    /// The attribute's value, in the host.
    pub range: Range,
    pub target: String,
}

impl SrcLink {
    /// The file the value names from the directory of `host`, when there is one.
    ///
    /// A value is a request to the host's bundler, which may as well name a
    /// package or go through an alias. Only a path to a file that exists is taken
    /// for one, so that no link leads nowhere.
    pub(crate) fn resolve(&self, host: &Uri) -> Option<Uri> {
        let path = &self.target[..self.target.find(['?', '#']).unwrap_or(self.target.len())];
        if path.is_empty() || Path::new(path).has_root() {
            return None;
        }
        let mut file = workspace::uri_to_path(host)?;
        file.pop();
        for segment in path.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    if !file.pop() {
                        return None;
                    }
                }
                segment => file.push(segment),
            }
        }
        file.is_file().then(|| workspace::path_to_uri(&file))
    }
}

pub(crate) type HostIndex = DashMap<Uri, HostEntry>;

/// What a new text of a host makes of its blocks.
pub(crate) struct Reconciled {
    /// The host's blocks now. One whose text did not change keeps the diagnostics
    /// of its slot; any other has none yet.
    pub blocks: Vec<BlockSlot>,
    /// The states to store: blocks that are new, whose text changed, or whose
    /// unchanged text now stands under another key.
    pub installs: Vec<(Uri, DocumentState)>,
    /// Keys of the previous blocks that name no block any more.
    pub removed: Vec<Uri>,
    pub src_links: Vec<SrcLink>,
}

/// Scan `text` and match its Sass blocks against the previous ones. Reads
/// `documents` and changes nothing: the caller stores the result.
///
/// A block is parsed only when no previous block of the host had its text. An
/// edit outside every block therefore parses nothing, and neither does a block
/// inserted above the others, which only gives them new keys.
pub(crate) fn reconcile(
    host: &Uri,
    version: i32,
    prev: Option<&HostEntry>,
    documents: &DashMap<Uri, DocumentState>,
    text: &str,
    dialect: &HostDialect,
) -> Reconciled {
    let prev_blocks = prev.map_or(&[][..], |entry| &entry.blocks);
    let (found, src_links) = sass_blocks(host, text, dialect);

    let mut result = Reconciled {
        blocks: Vec::new(),
        installs: Vec::new(),
        removed: Vec::new(),
        src_links,
    };
    for (mut slot, block_text) in found {
        let holds_text = |prev: &&BlockSlot| {
            prev.syntax == slot.syntax
                && documents
                    .get(&prev.key)
                    .is_some_and(|doc| doc.text == block_text)
        };

        if let Some(prev) = prev_blocks
            .iter()
            .find(|prev| prev.key == slot.key)
            .filter(holds_text)
        {
            slot.diagnostics.clone_from(&prev.diagnostics);
        } else {
            let state = prev_blocks
                .iter()
                .filter(holds_text)
                .find_map(|prev| documents.get(&prev.key).map(|doc| restate(&doc, version)))
                .or_else(|| parse_block(block_text, slot.syntax, version));
            let Some(state) = state else {
                tracing::error!(key = ?slot.key, "parser panic");
                continue;
            };
            result.installs.push((slot.key.clone(), state));
        }
        result.blocks.push(slot);
    }
    result.removed = prev_blocks
        .iter()
        .map(|slot| &slot.key)
        .filter(|key| result.blocks.iter().all(|slot| slot.key != **key))
        .cloned()
        .collect();
    result
}

/// The Sass blocks of a host's text, each with its slot, not checked yet, and its
/// own text, and the host's `src` links.
fn sass_blocks<'t>(
    host: &Uri,
    text: &'t str,
    dialect: &HostDialect,
) -> (Vec<(BlockSlot, &'t str)>, Vec<SrcLink>) {
    let line_index = LineIndex::new(text);
    let position = |offset: TextSize| {
        let origin = Origin::at(text, &line_index, offset);
        Position::new(origin.line, origin.character)
    };
    let mut blocks = Vec::new();
    let mut src_links = Vec::new();
    for tag in scan(text, dialect) {
        if let Some(src) = tag.src {
            src_links.push(SrcLink {
                range: Range::new(position(src.start()), position(src.end())),
                target: text[usize::from(src.start())..usize::from(src.end())].to_owned(),
            });
        }
        let Some(syntax) = tag.syntax() else {
            continue;
        };
        let range = tag.doc_range;
        let block_text = &text[usize::from(range.start())..usize::from(range.end())];
        if syntax.is_indented() && has_base_indent(block_text) {
            continue;
        }
        blocks.push((
            BlockSlot {
                key: block_key(host, tag.ordinal),
                origin: Origin::at(text, &line_index, range.start()),
                end: position(range.end()),
                syntax,
                diagnostics: None,
            },
            block_text,
        ));
    }
    (blocks, src_links)
}

/// A block of a host that is not open, parsed from the host's text on disk.
pub(crate) struct DiskBlock {
    pub slot: BlockSlot,
    pub state: DocumentState,
}

/// Parse every Sass block of `text`, the text on disk of a host that is not open.
/// Nothing of such a host is kept in `documents`, as nothing of a stylesheet that
/// is not open is, so there is no previous state to match the blocks against.
pub(crate) fn scan_disk(
    host: &Uri,
    text: &str,
    dialect: &HostDialect,
) -> (Vec<DiskBlock>, Vec<SrcLink>) {
    let (found, src_links) = sass_blocks(host, text, dialect);
    let blocks = found
        .into_iter()
        .filter_map(|(slot, block_text)| {
            let state = parse_block(block_text, slot.syntax, 0);
            if state.is_none() {
                tracing::error!(key = ?slot.key, "parser panic");
            }
            Some(DiskBlock {
                slot,
                state: state?,
            })
        })
        .collect();
    (blocks, src_links)
}

/// Whether indented Sass is indented as a whole, as a formatter of the host may
/// leave it. Its positions would not map onto the dedented text a compiler reads,
/// so such a block is left alone rather than reported as wrongly indented.
fn has_base_indent(text: &str) -> bool {
    text.split(['\n', '\r'])
        .find(|line| !line.trim().is_empty())
        .is_some_and(|line| line.starts_with([' ', '\t']))
}

fn parse_block(text: &str, syntax: Syntax, version: i32) -> Option<DocumentState> {
    let (green, errors) = worker::try_incremental_or_full(None, text, syntax)?;
    let symbols = Arc::new(symbols::collect_symbols(&SyntaxNode::new_root(
        green.clone(),
    )));
    Some(DocumentState {
        version,
        syntax,
        text: text.to_owned(),
        green,
        errors,
        line_index: LineIndex::new(text),
        symbols,
    })
}

fn restate(doc: &DocumentState, version: i32) -> DocumentState {
    DocumentState {
        version,
        syntax: doc.syntax,
        text: doc.text.clone(),
        green: doc.green.clone(),
        errors: doc.errors.clone(),
        line_index: doc.line_index.clone(),
        symbols: Arc::clone(&doc.symbols),
    }
}

/// The functions the host of `uri` resolves itself; none for a document that is
/// no block.
pub(crate) fn host_functions(hosts: &HostIndex, uri: &Uri) -> &'static [&'static str] {
    super::key::split(uri)
        .and_then(|(host, _)| hosts.get(&host).map(|entry| entry.dialect.host_functions))
        .unwrap_or(&[])
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use expect_test::{Expect, expect};

    use super::*;
    use crate::embedded::dialect::VUE;

    struct Host {
        uri: Uri,
        documents: DashMap<Uri, DocumentState>,
        entry: Option<HostEntry>,
        version: i32,
    }

    impl Host {
        fn new() -> Self {
            Self {
                uri: "file:///p/App.vue".parse().unwrap(),
                documents: DashMap::new(),
                entry: None,
                version: 0,
            }
        }

        /// Reconcile with `text`, store the result as the worker does, and
        /// render what happened.
        fn update(&mut self, text: &str) -> String {
            self.version += 1;
            let parses_before = worker::parse_count();
            let reconciled = reconcile(
                &self.uri,
                self.version,
                self.entry.as_ref(),
                &self.documents,
                text,
                &VUE,
            );
            let parses = worker::parse_count() - parses_before;

            let mut out = format!("parses: {parses}\n");
            for key in &reconciled.removed {
                writeln!(out, "removed {}", fragment(key)).unwrap();
                self.documents.remove(key);
            }
            let installed: Vec<Uri> = reconciled.installs.iter().map(|i| i.0.clone()).collect();
            for (key, state) in reconciled.installs {
                self.documents.insert(key, state);
            }
            let mut blocks = reconciled.blocks;
            for slot in &mut blocks {
                let doc = self.documents.get(&slot.key).unwrap();
                writeln!(
                    out,
                    "{} {:?} {}:{}..{}:{} {} {:?}",
                    fragment(&slot.key),
                    slot.syntax,
                    slot.origin.line,
                    slot.origin.character,
                    slot.end.line,
                    slot.end.character,
                    match (installed.contains(&slot.key), &slot.diagnostics) {
                        (true, _) => "installed",
                        (false, Some(_)) => "kept",
                        (false, None) => "kept unchecked",
                    },
                    doc.text,
                )
                .unwrap();
                slot.diagnostics = Some(Vec::new());
            }
            for link in &reconciled.src_links {
                writeln!(out, "src {:?}", link.target).unwrap();
            }
            self.entry = Some(HostEntry {
                version: Some(self.version),
                dialect: &VUE,
                blocks,
                src_links: reconciled.src_links,
            });
            out
        }
    }

    fn fragment(key: &Uri) -> &str {
        key.as_str().split_once('#').unwrap().1
    }

    fn check(host: &mut Host, text: &str, expect: &Expect) {
        expect.assert_eq(&host.update(text));
    }

    #[test]
    fn first_text_parses_each_sass_block() {
        let mut host = Host::new();
        check(
            &mut host,
            "<template/>\n<style lang=\"scss\">\n.a {}\n</style>\n<style>.css {}</style>\n<style lang=\"less\">.l {}</style>\n<style lang=\"sass\">\n.b\n  c: d\n</style>\n",
            &expect![[r#"
                parses: 2
                style-0 Scss 2:0..3:0 installed ".a {}\n"
                style-3 Sass 7:0..9:0 installed ".b\n  c: d\n"
            "#]],
        );
    }

    #[test]
    fn edit_outside_the_blocks_parses_nothing() {
        let mut host = Host::new();
        host.update("<template><p/></template>\n<style lang=\"scss\">\n.a {}\n</style>\n");
        check(
            &mut host,
            "<template><p>longer</p></template>\n<style lang=\"scss\">\n.a {}\n</style>\n<script>let x</script>\n",
            &expect![[r#"
                parses: 0
                style-0 Scss 2:0..3:0 kept ".a {}\n"
            "#]],
        );
    }

    #[test]
    fn moved_block_keeps_its_state_under_a_new_origin() {
        let mut host = Host::new();
        host.update("<template/>\n<style lang=\"scss\">.a {}</style>\n");
        check(
            &mut host,
            "<template>\n\n</template>\n<i/><style lang=\"scss\">.a {}</style>\n",
            &expect![[r#"
                parses: 0
                style-0 Scss 3:23..3:28 kept ".a {}"
            "#]],
        );
    }

    #[test]
    fn changed_block_is_the_only_one_parsed() {
        let mut host = Host::new();
        host.update("<style lang=\"scss\">.a {}</style>\n<style lang=\"scss\">.b {}</style>\n");
        check(
            &mut host,
            "<style lang=\"scss\">.a {}</style>\n<style lang=\"scss\">.b { c: d }</style>\n",
            &expect![[r#"
                parses: 1
                style-0 Scss 0:19..0:24 kept ".a {}"
                style-1 Scss 1:19..1:30 installed ".b { c: d }"
            "#]],
        );
    }

    #[test]
    fn block_inserted_above_rekeys_without_parsing_the_rest() {
        let mut host = Host::new();
        host.update("<style lang=\"scss\">.a {}</style>\n");
        check(
            &mut host,
            "<style lang=\"scss\">.new {}</style>\n<style lang=\"scss\">.a {}</style>\n",
            &expect![[r#"
                parses: 1
                style-0 Scss 0:19..0:26 installed ".new {}"
                style-1 Scss 1:19..1:24 installed ".a {}"
            "#]],
        );
    }

    #[test]
    fn block_removed_above_rekeys_and_drops_the_last_key() {
        let mut host = Host::new();
        host.update("<style lang=\"scss\">.a {}</style>\n<style lang=\"scss\">.b {}</style>\n");
        check(
            &mut host,
            "<style lang=\"scss\">.b {}</style>\n",
            &expect![[r#"
                parses: 0
                removed style-1
                style-0 Scss 0:19..0:24 installed ".b {}"
            "#]],
        );
    }

    #[test]
    fn block_that_stops_being_sass_is_removed() {
        let mut host = Host::new();
        host.update("<style lang=\"scss\">.a {}</style>\n");
        check(
            &mut host,
            "<style lang=\"less\">.a {}</style>\n",
            &expect![[r#"
                parses: 0
                removed style-0
            "#]],
        );
    }

    #[test]
    fn syntax_change_parses_the_same_text_again() {
        let mut host = Host::new();
        host.update("<style lang=\"scss\">\n.a\n  b: c\n</style>\n");
        check(
            &mut host,
            "<style lang=\"sass\">\n.a\n  b: c\n</style>\n",
            &expect![[r#"
                parses: 1
                style-0 Sass 1:0..3:0 installed ".a\n  b: c\n"
            "#]],
        );
    }

    #[test]
    fn src_tag_is_a_link_and_no_block() {
        let mut host = Host::new();
        check(
            &mut host,
            "<style lang=\"scss\" src=\"./a.scss\"></style>\n",
            &expect![[r#"
                parses: 0
                src "./a.scss"
            "#]],
        );
    }

    #[test]
    fn indented_sass_with_a_base_indent_is_left_alone() {
        let mut host = Host::new();
        check(
            &mut host,
            "<style lang=\"sass\">\n\n  .a\n    b: c\n</style>\n<style lang=\"scss\">\n  .a {}\n</style>\n",
            &expect![[r#"
                parses: 1
                style-1 Scss 6:0..7:0 installed "  .a {}\n"
            "#]],
        );
    }

    #[test]
    fn unclosed_block_runs_to_the_end() {
        let mut host = Host::new();
        check(
            &mut host,
            "<template/>\n<style lang=\"scss\">\n.a { b: $",
            &expect![[r#"
                parses: 1
                style-0 Scss 2:0..2:9 installed ".a { b: $"
            "#]],
        );
    }
}

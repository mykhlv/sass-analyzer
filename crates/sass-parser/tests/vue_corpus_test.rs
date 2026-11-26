//! Corpus test for `.vue` Single File Components.
//!
//! Walks every `.vue` file in the Element Plus corpus, extracts `<style>`
//! blocks that declare `lang="scss"` or `lang="sass"`, and parses each one
//! through the same parser the LSP uses.
//!
//! The test is `#[ignore]`d because it needs the corpus:
//!   cd test-corpus && bash download.sh element-plus
//!   `cargo test -p sass-parser --test vue_corpus_test -- --ignored --nocapture`

use std::fmt::Write;
use std::path::{Path, PathBuf};

fn corpus_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-corpus")
}

// ── Minimal style-tag extractor ─────────────────────────────────────
//
// Not a real HTML parser — just enough to find `<style …>…</style>` pairs
// and read their `lang` attribute, the same way the LSP's scanner does for
// the purpose of deciding what to parse.

struct StyleBlock {
    lang: &'static str,
    content: String,
    /// 0-based byte offset where the content starts inside the host file.
    offset: usize,
}

fn extract_style_blocks(text: &str) -> Vec<StyleBlock> {
    let mut blocks = Vec::new();
    let mut search_from = 0;

    while let Some(tag_start) = text[search_from..].find("<style").map(|i| i + search_from) {
        let after_tag = tag_start + "<style".len();
        // The character right after `<style` must be whitespace or `>`.
        if !matches!(
            text.as_bytes().get(after_tag),
            Some(b' ' | b'\t' | b'\n' | b'\r' | b'>')
        ) {
            search_from = after_tag;
            continue;
        }

        let Some(tag_end) = text[after_tag..].find('>').map(|i| i + after_tag) else {
            break;
        };
        let attrs = &text[after_tag..tag_end];

        let lang = if let Some(pos) = attrs.find("lang") {
            let rest = &attrs[pos + 4..];
            let rest = rest.trim_start_matches(|c: char| c == '=' || c.is_ascii_whitespace());
            let (quote, rest) = if let Some(r) = rest.strip_prefix('"') {
                ('"', r)
            } else if let Some(r) = rest.strip_prefix('\'') {
                ('\'', r)
            } else {
                search_from = tag_end + 1;
                continue;
            };
            let end = rest.find(quote).unwrap_or(rest.len());
            &rest[..end]
        } else {
            "css"
        };

        let content_start = tag_end + 1;
        let close_tag = "</style";
        let content_end = text[content_start..]
            .find(close_tag)
            .map_or(text.len(), |i| i + content_start);

        let parsed_lang = match lang {
            "scss" => "scss",
            "sass" => "sass",
            _ => {
                search_from = content_end + close_tag.len();
                continue;
            }
        };

        blocks.push(StyleBlock {
            lang: parsed_lang,
            content: text[content_start..content_end].to_owned(),
            offset: content_start,
        });

        search_from = content_end + close_tag.len();
    }

    blocks
}

// ── File collection ─────────────────────────────────────────────────

fn collect_vue_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_recursive(dir, &mut files);
    files.sort();
    files
}

fn collect_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.is_dir() {
            collect_recursive(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "vue") {
            out.push(path);
        }
    }
}

// ── Test ─────────────────────────────────────────────────────────────

struct FileResult {
    path: PathBuf,
    blocks_found: usize,
    blocks_parsed: usize,
    round_trip_failures: Vec<String>,
    total_errors: usize,
}

fn parse_vue_corpus(dir: &Path) -> Vec<FileResult> {
    let files = collect_vue_files(dir);
    assert!(
        !files.is_empty(),
        "no .vue files found in {}",
        dir.display()
    );

    files
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
            let blocks = extract_style_blocks(&text);

            let mut round_trip_failures = Vec::new();
            let mut total_errors = 0;
            let mut blocks_parsed = 0;

            for block in &blocks {
                // Every byte range the extractor reports must be valid.
                assert!(
                    block.offset <= text.len(),
                    "{}: block offset {} is past end of file ({})",
                    path.display(),
                    block.offset,
                    text.len(),
                );
                assert!(
                    block.offset + block.content.len() <= text.len(),
                    "{}: block end {} is past end of file ({})",
                    path.display(),
                    block.offset + block.content.len(),
                    text.len(),
                );

                let parse_fn = if block.lang == "sass" {
                    sass_parser::parse_sass
                } else {
                    sass_parser::parse_scss
                };

                let (green, errors) = parse_fn(&block.content);
                blocks_parsed += 1;

                let tree = sass_parser::syntax::SyntaxNode::new_root(green);
                if tree.text().to_string() != block.content {
                    round_trip_failures.push(format!(
                        "block at byte {} (lang={})",
                        block.offset, block.lang,
                    ));
                }
                total_errors += errors.len();
            }

            FileResult {
                path,
                blocks_found: blocks.len(),
                blocks_parsed,
                round_trip_failures,
                total_errors,
            }
        })
        .collect()
}

#[test]
#[ignore = "requires downloading test corpus"]
fn vue_corpus_element_plus() {
    let dir = corpus_root().join("element-plus");
    assert!(
        dir.exists(),
        "Element Plus corpus not found at {}. Run: cd test-corpus && bash download.sh element-plus",
        dir.display()
    );

    let results = parse_vue_corpus(&dir);

    let total_files = results.len();
    let files_with_blocks: usize = results.iter().filter(|r| r.blocks_found > 0).count();
    let total_blocks: usize = results.iter().map(|r| r.blocks_parsed).sum();
    let total_errors: usize = results.iter().map(|r| r.total_errors).sum();
    let rt_failures: Vec<_> = results
        .iter()
        .filter(|r| !r.round_trip_failures.is_empty())
        .collect();

    let mut report = String::new();
    writeln!(report, "\n=== Element Plus Vue corpus report ===").unwrap();
    writeln!(report, "  .vue files scanned:  {total_files}").unwrap();
    writeln!(report, "  files with SCSS/Sass blocks: {files_with_blocks}").unwrap();
    writeln!(report, "  style blocks parsed: {total_blocks}").unwrap();
    writeln!(report, "  total parse errors:  {total_errors}").unwrap();

    assert!(
        files_with_blocks >= 40,
        "expected at least 40 .vue files with SCSS/Sass style blocks, found {files_with_blocks}. \
         The corpus may be incomplete — rerun: cd test-corpus && bash download.sh element-plus",
    );

    if !rt_failures.is_empty() {
        writeln!(report, "\n  ROUND-TRIP FAILURES:").unwrap();
        for r in &rt_failures {
            let rel = r.path.strip_prefix(&dir).unwrap_or(&r.path);
            writeln!(report, "    {}", rel.display()).unwrap();
            for f in &r.round_trip_failures {
                writeln!(report, "      {f}").unwrap();
            }
        }
    }

    eprint!("{report}");

    assert!(
        rt_failures.is_empty(),
        "round-trip failed for {} files (see report above)",
        rt_failures.len(),
    );
}

#[test]
fn style_block_extractor_works() {
    let vue = r#"<template><div/></template>
<style lang="scss" scoped>
.card { color: red; }
</style>
<style lang="sass">
.nav
  display: flex
</style>
<style>
.plain { color: blue; }
</style>"#;

    let blocks = extract_style_blocks(vue);
    assert_eq!(
        blocks.len(),
        2,
        "should find 2 blocks (scss + sass, not plain css)"
    );
    assert_eq!(blocks[0].lang, "scss");
    assert!(blocks[0].content.contains(".card"));
    assert_eq!(blocks[1].lang, "sass");
    assert!(blocks[1].content.contains(".nav"));
}

#[test]
fn extractor_handles_no_style_blocks() {
    let vue = "<template><div/></template>\n<script setup></script>\n";
    assert!(extract_style_blocks(vue).is_empty());
}

#[test]
fn extractor_skips_non_sass_languages() {
    let vue = r#"<style lang="less">.x { color: red; }</style>
<style lang="stylus">.x { color: red; }</style>
<style lang="postcss">.x { color: red; }</style>"#;
    assert!(extract_style_blocks(vue).is_empty());
}

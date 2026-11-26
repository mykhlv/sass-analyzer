//! Corpus test for the style blocks of `.vue` files, found by the server's own
//! scanner.
//!
//! The corpus test is `#[ignore]`d because it needs the corpus:
//!   cd test-corpus && bash download.sh element-plus
//!   `cargo test -p sass-lsp --test vue_corpus_test -- --ignored --nocapture`

use std::fmt::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};

use sass_lsp::test_support::Syntax;
use sass_lsp::test_support::dialect::{ASTRO, SVELTE, VUE, dialect_for_path};
use sass_lsp::test_support::scan::{StyleLang, StyleTag, scan};
use sass_parser::syntax::SyntaxNode;
use sass_parser::text_range::TextRange;

const MIN_FILES_WITH_SCSS: usize = 40;

fn corpus_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-corpus")
}

fn collect_vue_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_vue_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "vue") {
            out.push(path);
        }
    }
}

fn bytes(range: TextRange) -> Range<usize> {
    u32::from(range.start()) as usize..u32::from(range.end()) as usize
}

fn slice(text: &str, range: TextRange) -> Result<&str, String> {
    let bytes = bytes(range);
    text.get(bytes.clone()).ok_or_else(|| {
        format!(
            "{bytes:?} is out of bounds or off a char boundary (len {})",
            text.len()
        )
    })
}

/// What the scanner promises of the tags of one host, whatever is in it.
fn check_tags(text: &str, tags: &[StyleTag]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut previous_end = 0;

    for (index, tag) in tags.iter().enumerate() {
        let mut problem = |what: String| problems.push(format!("tag {index}: {what}"));

        if tag.ordinal as usize != index {
            problem(format!("ordinal is {}", tag.ordinal));
        }

        let ranges = [
            ("tag_range", Some(tag.tag_range)),
            ("content_range", Some(tag.content_range)),
            ("doc_range", Some(tag.doc_range)),
            ("src", tag.src),
        ];
        let mut sliceable = true;
        for (name, range) in ranges {
            if let Some(Err(e)) = range.map(|range| slice(text, range)) {
                problem(format!("{name} {e}"));
                sliceable = false;
            }
        }
        if !sliceable {
            continue;
        }

        let (opening, content, doc) = (
            bytes(tag.tag_range),
            bytes(tag.content_range),
            bytes(tag.doc_range),
        );
        if opening.start < previous_end {
            problem(format!(
                "starts at {} inside the tag before it",
                opening.start
            ));
        }
        if !text[opening.clone()].starts_with('<') || !text[opening.clone()].ends_with('>') {
            problem(format!("tag_range holds {:?}", &text[opening.clone()]));
        }
        if content.start != opening.end {
            problem(format!(
                "content starts at {}, the tag ends at {}",
                content.start, opening.end
            ));
        }
        if doc.start < content.start || doc.end != content.end {
            problem(format!(
                "doc_range {doc:?} is no tail of content_range {content:?}"
            ));
        }
        if tag.closed != text[content.end..].starts_with("</style") {
            problem(format!(
                "closed is {}, which the text after the content denies",
                tag.closed
            ));
        }
        if !tag.closed && content.end != text.len() {
            problem("an unclosed tag stops before the end of the host".to_owned());
        }
        previous_end = content.end;
    }

    problems
}

#[derive(Default)]
struct Stats {
    files: usize,
    files_with_scss: usize,
    tags: usize,
    scss_blocks: usize,
    sass_blocks: usize,
    skipped_blocks: usize,
    parse_errors: usize,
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

    let mut files = Vec::new();
    collect_vue_files(&dir, &mut files);
    files.sort();
    assert!(
        !files.is_empty(),
        "no .vue files found in {}",
        dir.display()
    );

    let mut stats = Stats::default();
    let mut failures = String::new();
    let mut files_with_errors = String::new();

    for path in &files {
        let rel = path.strip_prefix(&dir).unwrap_or(path).display();
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        let dialect = dialect_for_path(path).expect("a .vue file has a dialect");
        assert!(
            std::ptr::eq(dialect, &raw const VUE),
            "{rel}: not the Vue dialect"
        );

        let tags = scan(&text, dialect);
        stats.files += 1;
        stats.tags += tags.len();

        let problems = check_tags(&text, &tags);
        for problem in &problems {
            writeln!(failures, "    {rel}: {problem}").unwrap();
        }
        if !problems.is_empty() {
            continue;
        }

        let mut has_scss = false;
        for tag in &tags {
            let Some(syntax) = tag.syntax() else {
                stats.skipped_blocks += 1;
                continue;
            };
            if syntax == Syntax::Sass {
                stats.sass_blocks += 1;
                continue;
            }
            has_scss = true;
            stats.scss_blocks += 1;

            let content = &text[bytes(tag.doc_range)];
            let (green, errors) = sass_parser::parse_scss(content);
            if SyntaxNode::new_root(green).text() != content {
                writeln!(
                    failures,
                    "    {rel}: block {} does not round-trip",
                    tag.ordinal
                )
                .unwrap();
            }
            if !errors.is_empty() {
                stats.parse_errors += errors.len();
                writeln!(
                    files_with_errors,
                    "    {rel}: block {}: {} ({} in all)",
                    tag.ordinal,
                    errors[0].0,
                    errors.len()
                )
                .unwrap();
            }
        }
        stats.files_with_scss += usize::from(has_scss);
    }

    eprintln!("\n=== Element Plus Vue corpus report ===");
    eprintln!("  .vue files scanned:      {}", stats.files);
    eprintln!("  files with SCSS blocks:  {}", stats.files_with_scss);
    eprintln!("  <style> tags found:      {}", stats.tags);
    eprintln!("  SCSS blocks parsed:      {}", stats.scss_blocks);
    eprintln!("  indented blocks:         {}", stats.sass_blocks);
    eprintln!("  tags that are not Sass:  {}", stats.skipped_blocks);
    eprintln!("  parse errors:            {}", stats.parse_errors);
    if !files_with_errors.is_empty() {
        eprintln!("\n  BLOCKS WITH PARSE ERRORS:\n{files_with_errors}");
    }
    if !failures.is_empty() {
        eprintln!("\n  FAILURES:\n{failures}");
    }

    assert!(
        failures.is_empty(),
        "the scanner or the round-trip failed (see report above)"
    );
    assert!(
        stats.files_with_scss >= MIN_FILES_WITH_SCSS,
        "expected at least {MIN_FILES_WITH_SCSS} .vue files with SCSS blocks, found {}. \
         The corpus may be incomplete — rerun: cd test-corpus && bash download.sh element-plus",
        stats.files_with_scss,
    );
}

const SFC: &str = r#"<template><div class="card">é</div></template>
<script setup lang="ts">const style = "<style lang='scss'>";</script>
<style lang="scss" scoped>
.card { color: red; }
</style>
<style lang="sass">
.nav
  display: flex
</style>
<style>
.plain { color: blue; }
</style>
<style lang="less">.x { color: red; }</style>
<style lang="scss" src="./a.scss"></style>
"#;

#[test]
fn scan_finds_every_style_tag_in_order() {
    let tags = scan(SFC, &VUE);
    assert_eq!(check_tags(SFC, &tags), Vec::<String>::new());

    let langs: Vec<_> = tags.iter().map(|tag| tag.lang).collect();
    assert_eq!(
        langs,
        [
            StyleLang::Scss,
            StyleLang::Sass,
            StyleLang::Css,
            StyleLang::Other,
            StyleLang::Scss
        ]
    );
    let syntaxes: Vec<_> = tags.iter().map(StyleTag::syntax).collect();
    assert_eq!(
        syntaxes,
        [Some(Syntax::Scss), Some(Syntax::Sass), None, None, None]
    );
    assert!(tags[0].scoped);
    assert!(tags.iter().all(|tag| tag.closed));
}

#[test]
fn scss_block_round_trips_through_the_parser() {
    let tags = scan(SFC, &VUE);
    let content = &SFC[bytes(tags[0].doc_range)];
    assert_eq!(content, ".card { color: red; }\n");

    let (green, errors) = sass_parser::parse_scss(content);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(SyntaxNode::new_root(green).text().to_string(), content);
}

#[test]
fn host_without_style_tags_has_no_blocks() {
    let text = "<template><div/></template>\n<script setup></script>\n";
    assert!(scan(text, &VUE).is_empty());
}

#[test]
fn check_tags_reports_a_broken_tag() {
    let mut tags = scan(SFC, &VUE);
    tags[1].ordinal = 7;
    let problems = check_tags(SFC, &tags);
    assert_eq!(problems, ["tag 1: ordinal is 7"]);

    let text = "<style lang=\"scss\">é</style>";
    let mut tags = scan(text, &VUE);
    let start = tags[0].doc_range.start();
    tags[0].doc_range = TextRange::new(start, start + sass_parser::text_range::TextSize::from(1));
    assert_eq!(check_tags(text, &tags).len(), 1);
}

#[test]
fn dialect_follows_the_extension() {
    let dialect = |path: &str| dialect_for_path(Path::new(path)).map(std::ptr::from_ref);
    assert_eq!(dialect("/a/B.vue"), Some(&raw const VUE));
    assert_eq!(dialect("/a/B.svelte"), Some(&raw const SVELTE));
    assert_eq!(dialect("/a/B.astro"), Some(&raw const ASTRO));
    assert_eq!(dialect("/a/b.scss"), None);
}

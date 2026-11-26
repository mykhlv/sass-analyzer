//! Finds the `<style>` tags of a host document.
//!
//! Not an HTML parser: the scanner reads only what decides where a style block
//! starts and ends — comments, the raw text of `<script>` and `<style>`, their
//! quote-aware attribute lists and a frontmatter fence. It never fails and reports
//! nothing, so whatever is wrong elsewhere in the host cannot reach a block.
//!
//! Byte ranges only, no LSP types.

use std::ops::Range;

use sass_parser::text_range::{TextRange, TextSize};

use super::dialect::HostDialect;
use crate::syntax::Syntax;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StyleLang {
    Scss,
    Sass,
    /// Plain CSS, which is also what a tag that names no language holds.
    Css,
    /// A language that is not ours: Less, Stylus, `PostCSS`.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each is an attribute of the tag, independent of the others"
)]
pub(crate) struct StyleTag {
    /// Position among all the `<style>` tags of the host, whatever their language.
    pub ordinal: u32,
    /// The opening tag, `<` to `>`.
    pub tag_range: TextRange,
    /// The raw text between the opening tag and `</style`.
    pub content_range: TextRange,
    /// The part of the content that is the block's document: the content without
    /// the rest of the tag's line, when that rest is blank.
    pub doc_range: TextRange,
    pub lang: StyleLang,
    /// The value of a `src` attribute, without its quotes.
    pub src: Option<TextRange>,
    pub scoped: bool,
    pub module: bool,
    /// Whether an attribute tells the host's compiler to leave the tag as it is.
    pub raw: bool,
    /// False when the content runs to the end of the host for want of `</style`.
    pub closed: bool,
}

impl StyleTag {
    /// The syntax of the block's own text: `None` when that is not Sass, when the
    /// tag takes its styles from `src`, or when its content is not compiled.
    pub(crate) fn syntax(&self) -> Option<Syntax> {
        if self.src.is_some() || self.raw {
            return None;
        }
        match self.lang {
            StyleLang::Scss => Some(Syntax::Scss),
            StyleLang::Sass => Some(Syntax::Sass),
            StyleLang::Css | StyleLang::Other => None,
        }
    }
}

pub(crate) fn scan(text: &str, dialect: &HostDialect) -> Vec<StyleTag> {
    let mut scanner = Scanner {
        text,
        bytes: text.as_bytes(),
        pos: 0,
    };
    if dialect.has_frontmatter {
        scanner.skip_frontmatter();
    }
    let mut tags = Vec::new();
    while let Some(lt) = scanner.find_byte(b'<') {
        scanner.pos = lt;
        if scanner.at(b"<!--") {
            let Some(end) = scanner.find(lt + 4, b"-->") else {
                break;
            };
            scanner.pos = end + 3;
        } else if scanner.at_tag(b"script") {
            scanner.pos += 1 + b"script".len();
            let Some(tag) = scanner.attributes() else {
                break;
            };
            if !tag.self_closing {
                let Some(end) = scanner.find(scanner.pos, b"</script") else {
                    break;
                };
                scanner.pos = end + b"</script".len();
            }
        } else if scanner.at_tag(b"style") {
            scanner.pos += 1 + b"style".len();
            let Some(tag) = scanner.attributes() else {
                break;
            };
            #[allow(clippy::cast_possible_truncation)]
            let ordinal = tags.len() as u32;
            tags.push(scanner.style_tag(ordinal, lt, &tag, dialect));
        } else {
            // Any other tag is passed over a byte at a time and its attributes are
            // not read: an unfinished quote in a template being typed would
            // otherwise swallow every block below it.
            scanner.pos += 1;
        }
    }
    tags
}

struct Attribute {
    name: Range<usize>,
    value: Option<Range<usize>>,
}

struct OpenTag {
    attributes: Vec<Attribute>,
    self_closing: bool,
}

struct Scanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl Scanner<'_> {
    fn at(&self, prefix: &[u8]) -> bool {
        self.bytes[self.pos..].starts_with(prefix)
    }

    /// Whether an opening tag named `name`, in any case, starts here.
    fn at_tag(&self, name: &[u8]) -> bool {
        let rest = &self.bytes[self.pos + 1..];
        rest.len() >= name.len()
            && rest[..name.len()].eq_ignore_ascii_case(name)
            && rest
                .get(name.len())
                .is_none_or(|&b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'))
    }

    fn find_byte(&self, byte: u8) -> Option<usize> {
        self.bytes[self.pos..]
            .iter()
            .position(|&b| b == byte)
            .map(|i| self.pos + i)
    }

    /// The first occurrence of `needle`, in any case, at or after `from`.
    fn find(&self, from: usize, needle: &[u8]) -> Option<usize> {
        self.bytes[from..]
            .windows(needle.len())
            .position(|w| w.eq_ignore_ascii_case(needle))
            .map(|i| from + i)
    }

    fn skip_while(&mut self, pred: impl Fn(u8) -> bool) {
        while self.bytes.get(self.pos).is_some_and(|&b| pred(b)) {
            self.pos += 1;
        }
    }

    /// Skip a leading script fenced by `---` lines. An unclosed fence takes the
    /// whole document.
    fn skip_frontmatter(&mut self) {
        let body = self.text.strip_prefix('\u{feff}').unwrap_or(self.text);
        let open = self.text.len() - body.trim_start().len();
        if !self.bytes[open..].starts_with(b"---") {
            return;
        }
        self.pos = open + 3;
        while self.pos < self.bytes.len() {
            let at_line_break = matches!(self.bytes[self.pos], b'\n' | b'\r');
            self.pos += 1;
            if at_line_break {
                self.skip_while(|b| matches!(b, b' ' | b'\t'));
                if self.at(b"---") {
                    self.pos += 3;
                    return;
                }
            }
        }
    }

    /// Read an attribute list up to and including the `>` that ends the tag.
    /// `None` when the document ends first.
    fn attributes(&mut self) -> Option<OpenTag> {
        let mut attributes = Vec::new();
        loop {
            self.skip_while(|b| b.is_ascii_whitespace());
            match *self.bytes.get(self.pos)? {
                b'>' => {
                    self.pos += 1;
                    return Some(OpenTag {
                        attributes,
                        self_closing: false,
                    });
                }
                b'/' => {
                    self.pos += 1;
                    if self.bytes.get(self.pos) == Some(&b'>') {
                        self.pos += 1;
                        return Some(OpenTag {
                            attributes,
                            self_closing: true,
                        });
                    }
                }
                _ => {
                    let attribute = self.attribute()?;
                    attributes.push(attribute);
                }
            }
        }
    }

    fn attribute(&mut self) -> Option<Attribute> {
        let name_start = self.pos;
        // The first byte belongs to the name whatever it is, as in HTML: a stray
        // `=` there must not stall the scanner.
        self.pos += 1;
        self.skip_while(|b| !b.is_ascii_whitespace() && !matches!(b, b'=' | b'>' | b'/'));
        let name = name_start..self.pos;

        self.skip_while(|b| b.is_ascii_whitespace());
        if self.bytes.get(self.pos) != Some(&b'=') {
            return Some(Attribute { name, value: None });
        }
        self.pos += 1;
        self.skip_while(|b| b.is_ascii_whitespace());

        let value = if let quote @ (b'"' | b'\'') = *self.bytes.get(self.pos)? {
            self.pos += 1;
            let end = self.find_byte(quote)?;
            let value = self.pos..end;
            self.pos = end + 1;
            value
        } else {
            let start = self.pos;
            self.skip_while(|b| !b.is_ascii_whitespace() && b != b'>');
            start..self.pos
        };
        Some(Attribute {
            name,
            value: Some(value),
        })
    }

    /// Build the tag whose opening tag runs from `start` to the current position,
    /// and move past its content.
    fn style_tag(
        &mut self,
        ordinal: u32,
        start: usize,
        tag: &OpenTag,
        dialect: &HostDialect,
    ) -> StyleTag {
        let content_start = self.pos;
        let (content_end, closed) = if tag.self_closing {
            (content_start, true)
        } else if let Some(end) = self.find(content_start, b"</style") {
            self.pos = end + b"</style".len();
            (end, true)
        } else {
            self.pos = self.bytes.len();
            (self.bytes.len(), false)
        };

        let attribute = |name: &str| {
            tag.attributes
                .iter()
                .find(|a| self.text[a.name.clone()].eq_ignore_ascii_case(name))
        };
        let lang = if let Some(lang) = attribute("lang") {
            lang_of(lang.value.clone().map_or("", |v| &self.text[v]), "")
        } else {
            dialect
                .extra_lang_attrs
                .iter()
                .find_map(|name| attribute(name)?.value.clone())
                .map_or(StyleLang::Css, |v| lang_of(&self.text[v], "text/"))
        };

        StyleTag {
            ordinal,
            tag_range: text_range(start..content_start),
            content_range: text_range(content_start..content_end),
            doc_range: text_range(self.doc_start(content_start, content_end)..content_end),
            lang,
            src: attribute("src")
                .and_then(|a| a.value.clone())
                .map(text_range),
            scoped: attribute("scoped").is_some(),
            module: attribute("module").is_some(),
            raw: dialect
                .raw_attrs
                .iter()
                .any(|name| attribute(name).is_some()),
            closed,
        }
    }

    /// Where the block's document starts: after the tag's line when nothing but
    /// blanks follows the tag on it, so that the document's first line is a line
    /// of its own; right after the tag otherwise.
    fn doc_start(&self, content_start: usize, content_end: usize) -> usize {
        let content = &self.bytes[content_start..content_end];
        let blanks = content
            .iter()
            .take_while(|&&b| matches!(b, b' ' | b'\t'))
            .count();
        match content[blanks..] {
            [b'\r', b'\n', ..] => content_start + blanks + 2,
            [b'\n' | b'\r', ..] => content_start + blanks + 1,
            _ => content_start,
        }
    }
}

/// The language a `lang` value names, or a MIME type with `prefix` stripped.
fn lang_of(value: &str, prefix: &str) -> StyleLang {
    let value = value.trim().to_ascii_lowercase();
    let Some(name) = value.strip_prefix(prefix) else {
        return StyleLang::Other;
    };
    match name {
        "scss" => StyleLang::Scss,
        "sass" => StyleLang::Sass,
        "css" | "" => StyleLang::Css,
        _ => StyleLang::Other,
    }
}

#[allow(clippy::cast_possible_truncation)]
fn text_range(range: Range<usize>) -> TextRange {
    TextRange::new(
        TextSize::from(range.start as u32),
        TextSize::from(range.end as u32),
    )
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use expect_test::{Expect, expect};

    use super::*;
    use crate::embedded::dialect::{ASTRO, SVELTE, VUE};

    fn slice(text: &str, range: TextRange) -> &str {
        &text[usize::from(range.start())..usize::from(range.end())]
    }

    fn render(text: &str, tags: &[StyleTag]) -> String {
        let mut out = String::new();
        for tag in tags {
            write!(out, "#{} {:?}", tag.ordinal, tag.lang).unwrap();
            for (flag, set) in [
                ("scoped", tag.scoped),
                ("module", tag.module),
                ("raw", tag.raw),
                ("unclosed", !tag.closed),
            ] {
                if set {
                    write!(out, " {flag}").unwrap();
                }
            }
            match tag.syntax() {
                Some(syntax) => writeln!(out, " -> {syntax:?}").unwrap(),
                None => writeln!(out, " -> skipped").unwrap(),
            }
            let mut ranges = vec![
                ("tag", tag.tag_range),
                ("content", tag.content_range),
                ("doc", tag.doc_range),
            ];
            ranges.extend(tag.src.map(|src| ("src", src)));
            for (label, range) in ranges {
                writeln!(out, "  {label:<7} {range:?} {:?}", slice(text, range)).unwrap();
            }
        }
        out
    }

    fn check_in(dialect: &HostDialect, text: &str, expect: &Expect) {
        let tags = scan(text, dialect);
        assert_invariants(text, &tags);
        expect.assert_eq(&render(text, &tags));
    }

    fn check(text: &str, expect: &Expect) {
        check_in(&VUE, text, expect);
    }

    fn assert_invariants(text: &str, tags: &[StyleTag]) {
        let mut previous_end = 0;
        for (i, tag) in tags.iter().enumerate() {
            assert_eq!(tag.ordinal as usize, i, "ordinals count the tags");
            let bounds = |r: TextRange| (usize::from(r.start()), usize::from(r.end()));
            let (tag_start, tag_end) = bounds(tag.tag_range);
            let (content_start, content_end) = bounds(tag.content_range);
            let (doc_start, doc_end) = bounds(tag.doc_range);
            assert!(previous_end <= tag_start, "tags overlap in {text:?}");
            assert_eq!(tag_end, content_start, "content follows the tag");
            assert!(content_start <= doc_start && doc_start <= doc_end);
            assert_eq!(doc_end, content_end, "the document ends with the content");
            assert!(content_end <= text.len());
            for offset in [tag_start, tag_end, doc_start, content_end] {
                assert!(text.is_char_boundary(offset), "{offset} in {text:?}");
            }
            if let Some(src) = tag.src {
                let (src_start, src_end) = bounds(src);
                assert!(tag_start < src_start && src_end < tag_end);
                assert!(text.is_char_boundary(src_start) && text.is_char_boundary(src_end));
            }
            let content = slice(text, tag.content_range).to_ascii_lowercase();
            assert!(!content.contains("</style"), "end tag inside {content:?}");
            assert!(
                tag.closed || content_end == text.len(),
                "unclosed runs to the end"
            );
            previous_end = content_end;
        }
    }

    // ── basics ──────────────────────────────────────────────────────

    #[test]
    fn single_line_block() {
        check(
            r#"<style lang="scss">body { }</style>"#,
            &expect![[r#"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..27 "body { }"
                  doc     19..27 "body { }"
            "#]],
        );
    }

    #[test]
    fn typical_component() {
        check(
            "<template>\n  <div class=\"a\">hi</div>\n</template>\n\n<script setup lang=\"ts\">\nconst a = 1\n</script>\n\n<style lang=\"scss\" scoped>\n.a {\n  color: red;\n}\n</style>\n",
            &expect![[r##"
                #0 Scss scoped -> Scss
                  tag     98..124 "<style lang=\"scss\" scoped>"
                  content 124..146 "\n.a {\n  color: red;\n}\n"
                  doc     125..146 ".a {\n  color: red;\n}\n"
            "##]],
        );
    }

    #[test]
    fn no_style_tags() {
        check("", &expect![""]);
        check("<template><div/></template>\n", &expect![""]);
    }

    #[test]
    fn multiple_blocks_count_every_style_tag() {
        check(
            "<style>\n.css {}\n</style>\n<style lang=\"scss\">\n.scss {}\n</style>\n<style lang=\"sass\">\n.sass\n  a: b\n</style>\n",
            &expect![[r##"
                #0 Css -> skipped
                  tag     0..7 "<style>"
                  content 7..16 "\n.css {}\n"
                  doc     8..16 ".css {}\n"
                #1 Scss -> Scss
                  tag     25..44 "<style lang=\"scss\">"
                  content 44..54 "\n.scss {}\n"
                  doc     45..54 ".scss {}\n"
                #2 Sass -> Sass
                  tag     63..82 "<style lang=\"sass\">"
                  content 82..96 "\n.sass\n  a: b\n"
                  doc     83..96 ".sass\n  a: b\n"
            "##]],
        );
    }

    #[test]
    fn adjacent_blocks() {
        check(
            r#"<style lang="scss">a{}</style><style lang="scss">b{}</style>"#,
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..22 "a{}"
                  doc     19..22 "a{}"
                #1 Scss -> Scss
                  tag     30..49 "<style lang=\"scss\">"
                  content 49..52 "b{}"
                  doc     49..52 "b{}"
            "##]],
        );
    }

    // ── document range ──────────────────────────────────────────────

    #[test]
    fn doc_starts_after_a_blank_rest_of_the_tag_line() {
        check(
            "<style lang=\"scss\">\n.a{}\n</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..25 "\n.a{}\n"
                  doc     20..25 ".a{}\n"
            "##]],
        );
    }

    #[test]
    fn doc_skips_trailing_blanks_of_the_tag_line() {
        check(
            "<style lang=\"scss\"> \t \n  .a{}\n</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..30 " \t \n  .a{}\n"
                  doc     23..30 "  .a{}\n"
            "##]],
        );
    }

    #[test]
    fn doc_starts_at_content_that_follows_the_tag() {
        check(
            "<style lang=\"scss\"> .a{}\n.b{}\n</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..30 " .a{}\n.b{}\n"
                  doc     19..30 " .a{}\n.b{}\n"
            "##]],
        );
    }

    #[test]
    fn doc_skips_one_line_break_only() {
        check(
            "<style lang=\"scss\">\n\n.a{}\n</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..26 "\n\n.a{}\n"
                  doc     20..26 "\n.a{}\n"
            "##]],
        );
    }

    #[test]
    fn doc_after_crlf_and_lone_cr() {
        check(
            "<style lang=\"scss\">\r\n.a{}\r\n</style>\r\n<style lang=\"scss\">\r.b{}\r</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..27 "\r\n.a{}\r\n"
                  doc     21..27 ".a{}\r\n"
                #1 Scss -> Scss
                  tag     37..56 "<style lang=\"scss\">"
                  content 56..62 "\r.b{}\r"
                  doc     57..62 ".b{}\r"
            "##]],
        );
    }

    #[test]
    fn empty_block() {
        check(
            r#"<style lang="scss"></style>"#,
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..19 ""
                  doc     19..19 ""
            "##]],
        );
    }

    #[test]
    fn whitespace_only_blocks() {
        check(
            "<style lang=\"scss\">  </style>\n<style lang=\"scss\">\n</style>\n<style lang=\"scss\">\n  \n</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..21 "  "
                  doc     19..21 "  "
                #1 Scss -> Scss
                  tag     30..49 "<style lang=\"scss\">"
                  content 49..50 "\n"
                  doc     50..50 ""
                #2 Scss -> Scss
                  tag     59..78 "<style lang=\"scss\">"
                  content 78..82 "\n  \n"
                  doc     79..82 "  \n"
            "##]],
        );
    }

    // ── attributes ──────────────────────────────────────────────────

    #[test]
    fn lang_values() {
        check(
            "<style lang=\"scss\"></style>\n<style lang=\"sass\"></style>\n<style lang=\"css\"></style>\n<style></style>\n<style lang=\"less\"></style>\n<style lang=\"stylus\"></style>\n<style lang=\"postcss\"></style>\n<style lang=\"SCSS\"></style>\n<style lang=\"\"></style>\n<style lang></style>\n",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..19 ""
                  doc     19..19 ""
                #1 Sass -> Sass
                  tag     28..47 "<style lang=\"sass\">"
                  content 47..47 ""
                  doc     47..47 ""
                #2 Css -> skipped
                  tag     56..74 "<style lang=\"css\">"
                  content 74..74 ""
                  doc     74..74 ""
                #3 Css -> skipped
                  tag     83..90 "<style>"
                  content 90..90 ""
                  doc     90..90 ""
                #4 Other -> skipped
                  tag     99..118 "<style lang=\"less\">"
                  content 118..118 ""
                  doc     118..118 ""
                #5 Other -> skipped
                  tag     127..148 "<style lang=\"stylus\">"
                  content 148..148 ""
                  doc     148..148 ""
                #6 Other -> skipped
                  tag     157..179 "<style lang=\"postcss\">"
                  content 179..179 ""
                  doc     179..179 ""
                #7 Scss -> Scss
                  tag     188..207 "<style lang=\"SCSS\">"
                  content 207..207 ""
                  doc     207..207 ""
                #8 Css -> skipped
                  tag     216..231 "<style lang=\"\">"
                  content 231..231 ""
                  doc     231..231 ""
                #9 Css -> skipped
                  tag     240..252 "<style lang>"
                  content 252..252 ""
                  doc     252..252 ""
            "##]],
        );
    }

    #[test]
    fn quote_styles() {
        check(
            "<style lang='scss'>a{}</style>\n<style lang=scss>b{}</style>\n<style lang = \"sass\" >c</style>\n<style\n  lang=\"scss\"\n  scoped\n>\nd{}\n</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang='scss'>"
                  content 19..22 "a{}"
                  doc     19..22 "a{}"
                #1 Scss -> Scss
                  tag     31..48 "<style lang=scss>"
                  content 48..51 "b{}"
                  doc     48..51 "b{}"
                #2 Sass -> Sass
                  tag     60..82 "<style lang = \"sass\" >"
                  content 82..83 "c"
                  doc     82..83 "c"
                #3 Scss scoped -> Scss
                  tag     92..123 "<style\n  lang=\"scss\"\n  scoped\n>"
                  content 123..128 "\nd{}\n"
                  doc     124..128 "d{}\n"
            "##]],
        );
    }

    #[test]
    fn scoped_and_module() {
        check(
            "<style lang=\"scss\" scoped>a{}</style>\n<style module lang=\"scss\">b{}</style>\n<style lang=\"scss\" module=\"classes\" scoped>c{}</style>\n<style SCOPED Lang=\"scss\">d{}</style>",
            &expect![[r##"
                #0 Scss scoped -> Scss
                  tag     0..26 "<style lang=\"scss\" scoped>"
                  content 26..29 "a{}"
                  doc     26..29 "a{}"
                #1 Scss module -> Scss
                  tag     38..64 "<style module lang=\"scss\">"
                  content 64..67 "b{}"
                  doc     64..67 "b{}"
                #2 Scss scoped module -> Scss
                  tag     76..119 "<style lang=\"scss\" module=\"classes\" scoped>"
                  content 119..122 "c{}"
                  doc     119..122 "c{}"
                #3 Scss scoped -> Scss
                  tag     131..157 "<style SCOPED Lang=\"scss\">"
                  content 157..160 "d{}"
                  doc     157..160 "d{}"
            "##]],
        );
    }

    #[test]
    fn first_of_duplicate_attributes_wins() {
        check(
            r#"<style lang="scss" lang="less">a{}</style>"#,
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..31 "<style lang=\"scss\" lang=\"less\">"
                  content 31..34 "a{}"
                  doc     31..34 "a{}"
            "##]],
        );
    }

    #[test]
    fn bound_and_lookalike_attributes_are_not_the_attribute() {
        check(
            "<style :lang=\"x\" data-lang=\"scss\" unscoped>a{}</style>",
            &expect![[r##"
                #0 Css -> skipped
                  tag     0..43 "<style :lang=\"x\" data-lang=\"scss\" unscoped>"
                  content 43..46 "a{}"
                  doc     43..46 "a{}"
            "##]],
        );
    }

    #[test]
    fn tag_end_inside_a_quoted_value() {
        check(
            "<style title=\"a > b\" data-x='</style>' lang=\"scss\">a{}</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..51 "<style title=\"a > b\" data-x='</style>' lang=\"scss\">"
                  content 51..54 "a{}"
                  doc     51..54 "a{}"
            "##]],
        );
    }

    #[test]
    fn src_is_recorded_and_the_tag_has_no_block() {
        check(
            "<style lang=\"scss\" src=\"./foo.scss\"></style>\n<style src='./bar.scss' lang=\"scss\" />\n<style lang=\"scss\" src=./baz.scss>ignored{}</style>\n<style lang=\"scss\" src>a{}</style>",
            &expect![[r##"
                #0 Scss -> skipped
                  tag     0..36 "<style lang=\"scss\" src=\"./foo.scss\">"
                  content 36..36 ""
                  doc     36..36 ""
                  src     24..34 "./foo.scss"
                #1 Scss -> skipped
                  tag     45..83 "<style src='./bar.scss' lang=\"scss\" />"
                  content 83..83 ""
                  doc     83..83 ""
                  src     57..67 "./bar.scss"
                #2 Scss -> skipped
                  tag     84..118 "<style lang=\"scss\" src=./baz.scss>"
                  content 118..127 "ignored{}"
                  doc     118..127 "ignored{}"
                  src     107..117 "./baz.scss"
                #3 Scss -> Scss
                  tag     136..159 "<style lang=\"scss\" src>"
                  content 159..162 "a{}"
                  doc     159..162 "a{}"
            "##]],
        );
    }

    #[test]
    fn self_closing() {
        check(
            "<style lang=\"scss\" />\n<style lang=\"scss\"/>\n<p>after</p>\n<style lang=\"scss\">a{}</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..21 "<style lang=\"scss\" />"
                  content 21..21 ""
                  doc     21..21 ""
                #1 Scss -> Scss
                  tag     22..42 "<style lang=\"scss\"/>"
                  content 42..42 ""
                  doc     42..42 ""
                #2 Scss -> Scss
                  tag     56..75 "<style lang=\"scss\">"
                  content 75..78 "a{}"
                  doc     75..78 "a{}"
            "##]],
        );
    }

    #[test]
    fn unquoted_value_takes_the_slash() {
        check(
            "<style lang=scss/>a{}</style>",
            &expect![[r##"
                #0 Other -> skipped
                  tag     0..18 "<style lang=scss/>"
                  content 18..21 "a{}"
                  doc     18..21 "a{}"
            "##]],
        );
    }

    // ── tag recognition ─────────────────────────────────────────────

    #[test]
    fn tag_names_in_any_case() {
        check(
            "<STYLE LANG=\"scss\">a{}</STYLE>\n<Style lang=\"scss\">b{}</sTyLe>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<STYLE LANG=\"scss\">"
                  content 19..22 "a{}"
                  doc     19..22 "a{}"
                #1 Scss -> Scss
                  tag     31..50 "<Style lang=\"scss\">"
                  content 50..53 "b{}"
                  doc     50..53 "b{}"
            "##]],
        );
    }

    #[test]
    fn longer_tag_names_are_other_tags() {
        check(
            "<styles lang=\"scss\">a{}</styles>\n<style-guide lang=\"scss\"/>\n<my-style lang=\"scss\">b{}</my-style>\n< style lang=\"scss\">c{}</style>",
            &expect![""],
        );
    }

    #[test]
    fn end_tag_ends_the_block_however_it_is_written() {
        check(
            "<style lang=\"scss\">a{}</style\n>\n<style lang=\"scss\">b{}</style foo>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..22 "a{}"
                  doc     19..22 "a{}"
                #1 Scss -> Scss
                  tag     32..51 "<style lang=\"scss\">"
                  content 51..54 "b{}"
                  doc     51..54 "b{}"
            "##]],
        );
    }

    #[test]
    fn block_content_is_raw_text() {
        check(
            "<style lang=\"scss\">\n// <style> <!-- <script>\na { content: \"<b>\"; }\n</style>\n<style lang=\"scss\">b{}</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..67 "\n// <style> <!-- <script>\na { content: \"<b>\"; }\n"
                  doc     20..67 "// <style> <!-- <script>\na { content: \"<b>\"; }\n"
                #1 Scss -> Scss
                  tag     76..95 "<style lang=\"scss\">"
                  content 95..98 "b{}"
                  doc     95..98 "b{}"
            "##]],
        );
    }

    #[test]
    fn comment_hides_tags() {
        check(
            "<!-- <style lang=\"scss\">a{}</style> -->\n<style lang=\"scss\">b{}</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     40..59 "<style lang=\"scss\">"
                  content 59..62 "b{}"
                  doc     59..62 "b{}"
            "##]],
        );
    }

    #[test]
    fn end_tag_in_a_comment_inside_a_block_still_ends_it() {
        check(
            "<style lang=\"scss\">\na{}\n<!-- </style> -->\n<style lang=\"scss\">b{}</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..29 "\na{}\n<!-- "
                  doc     20..29 "a{}\n<!-- "
                #1 Scss -> Scss
                  tag     42..61 "<style lang=\"scss\">"
                  content 61..64 "b{}"
                  doc     61..64 "b{}"
            "##]],
        );
    }

    #[test]
    fn unclosed_comment_hides_the_rest() {
        check("<!-- <style lang=\"scss\">a{}</style>", &expect![""]);
    }

    #[test]
    fn script_content_is_raw_text() {
        check(
            "<script>\nconst s = '<style lang=\"scss\">a{}</style>'\nconst t = a <b && c\n</script>\n<SCRIPT setup>const u = \"<style>\"</SCRIPT>\n<script src=\"x.js\" />\n<style lang=\"scss\">b{}</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     147..166 "<style lang=\"scss\">"
                  content 166..169 "b{}"
                  doc     166..169 "b{}"
            "##]],
        );
    }

    #[test]
    fn unclosed_script_hides_the_rest() {
        check(
            "<script>\nconst a = 1\n<style lang=\"scss\">a{}</style>",
            &expect![""],
        );
    }

    #[test]
    fn template_markup_does_not_disturb_the_scan() {
        check(
            "<template>\n  <p title=\"it's\" :class=\"a < b ? 'x' : \\\"y\\\"\">1 < 2 && it's</p>\n  <br/>\n  <template v-if=\"ok\"><span>'</span></template>\n</template>\n<i18n lang=\"json\">{ \"a\": \"<b>\" }</i18n>\n<style lang=\"scss\">a{}</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     184..203 "<style lang=\"scss\">"
                  content 203..206 "a{}"
                  doc     203..206 "a{}"
            "##]],
        );
    }

    // ── unfinished input ────────────────────────────────────────────

    #[test]
    fn unclosed_block_runs_to_the_end() {
        check(
            "<template/>\n<style lang=\"scss\">\n.a {\n  color: re",
            &expect![[r##"
                #0 Scss unclosed -> Scss
                  tag     12..31 "<style lang=\"scss\">"
                  content 31..48 "\n.a {\n  color: re"
                  doc     32..48 ".a {\n  color: re"
            "##]],
        );
    }

    #[test]
    fn unclosed_block_swallows_later_tags() {
        check(
            "<style lang=\"scss\">\n.a {}\n<style lang=\"sass\">\n.b",
            &expect![[r##"
                #0 Scss unclosed -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..48 "\n.a {}\n<style lang=\"sass\">\n.b"
                  doc     20..48 ".a {}\n<style lang=\"sass\">\n.b"
            "##]],
        );
    }

    #[test]
    fn unfinished_opening_tag_is_no_block() {
        check("<style", &expect![""]);
        check("<style lang=\"scss\"", &expect![""]);
        check("<style lang=\"scss>\n.a{}\n</style>", &expect![""]);
        check("<style lang=", &expect![""]);
        check("<style /", &expect![""]);
    }

    #[test]
    fn stray_equals_in_a_tag() {
        check(
            "<style = lang=\"scss\" ==>a{}</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..24 "<style = lang=\"scss\" ==>"
                  content 24..27 "a{}"
                  doc     24..27 "a{}"
            "##]],
        );
    }

    // ── text encoding ───────────────────────────────────────────────

    #[test]
    fn multibyte_text_around_and_inside() {
        check(
            "<p>é😀</p><style lang=\"scss\" title=\"é😀\" src=\"./кнопка.scss\">$ключ: \"😀\";</style>é",
            &expect![[r##"
                #0 Scss -> skipped
                  tag     13..73 "<style lang=\"scss\" title=\"é😀\" src=\"./кнопка.scss\">"
                  content 73..91 "$ключ: \"😀\";"
                  doc     73..91 "$ключ: \"😀\";"
                  src     52..71 "./кнопка.scss"
            "##]],
        );
    }

    #[test]
    fn byte_order_mark() {
        check(
            "\u{feff}<style lang=\"scss\">a{}</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     3..22 "<style lang=\"scss\">"
                  content 22..25 "a{}"
                  doc     22..25 "a{}"
            "##]],
        );
    }

    // ── dialects ────────────────────────────────────────────────────

    #[test]
    fn svelte_type_attribute() {
        check_in(
            &SVELTE,
            "<style type=\"text/scss\">a{}</style>\n<style type=\"text/sass\">b</style>\n<style type=\"text/css\">c{}</style>\n<style type=\"text/less\">d{}</style>\n<style type=\"scss\">e{}</style>\n<style type=\"text/scss\" lang=\"sass\">f</style>\n<style lang=\"text/scss\">g{}</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..24 "<style type=\"text/scss\">"
                  content 24..27 "a{}"
                  doc     24..27 "a{}"
                #1 Sass -> Sass
                  tag     36..60 "<style type=\"text/sass\">"
                  content 60..61 "b"
                  doc     60..61 "b"
                #2 Css -> skipped
                  tag     70..93 "<style type=\"text/css\">"
                  content 93..96 "c{}"
                  doc     93..96 "c{}"
                #3 Other -> skipped
                  tag     105..129 "<style type=\"text/less\">"
                  content 129..132 "d{}"
                  doc     129..132 "d{}"
                #4 Other -> skipped
                  tag     141..160 "<style type=\"scss\">"
                  content 160..163 "e{}"
                  doc     160..163 "e{}"
                #5 Sass -> Sass
                  tag     172..208 "<style type=\"text/scss\" lang=\"sass\">"
                  content 208..209 "f"
                  doc     208..209 "f"
                #6 Other -> skipped
                  tag     218..242 "<style lang=\"text/scss\">"
                  content 242..245 "g{}"
                  doc     242..245 "g{}"
            "##]],
        );
    }

    #[test]
    fn type_attribute_is_svelte_only() {
        check(
            r#"<style type="text/scss">a{}</style>"#,
            &expect![[r##"
                #0 Css -> skipped
                  tag     0..24 "<style type=\"text/scss\">"
                  content 24..27 "a{}"
                  doc     24..27 "a{}"
            "##]],
        );
    }

    #[test]
    fn svelte_component() {
        check_in(
            &SVELTE,
            "<script lang=\"ts\">\n  let count = 0;\n  const tag = \"<style>\";\n</script>\n\n<button on:click={() => count++} class:big={count > 3}>{count}</button>\n\n<style lang=\"scss\">\n  button { color: red; }\n</style>\n",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     145..164 "<style lang=\"scss\">"
                  content 164..190 "\n  button { color: red; }\n"
                  doc     165..190 "  button { color: red; }\n"
            "##]],
        );
    }

    #[test]
    fn svelte_style_nested_in_markup_is_a_block() {
        // Only the top-level tag is scoped by the compiler, but the preprocessor
        // that runs Sass reads every style tag of the component.
        check_in(
            &SVELTE,
            "<div>\n  <style lang=\"scss\">a{}</style>\n</div>\n{#if on}\n  <style lang=\"scss\">b{}</style>\n{/if}\n<svelte:head>\n  <style lang=\"sass\">c</style>\n</svelte:head>\n<style lang=\"scss\">d{}</style>\n",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     8..27 "<style lang=\"scss\">"
                  content 27..30 "a{}"
                  doc     27..30 "a{}"
                #1 Scss -> Scss
                  tag     57..76 "<style lang=\"scss\">"
                  content 76..79 "b{}"
                  doc     76..79 "b{}"
                #2 Sass -> Sass
                  tag     110..129 "<style lang=\"sass\">"
                  content 129..130 "c"
                  doc     129..130 "c"
                #3 Scss -> Scss
                  tag     154..173 "<style lang=\"scss\">"
                  content 173..176 "d{}"
                  doc     173..176 "d{}"
            "##]],
        );
    }

    #[test]
    fn svelte_expressions_do_not_disturb_the_scan() {
        check_in(
            &SVELTE,
            "<script context=\"module\">export const a = '<style lang=\"scss\">'</script>\n<p class:on={a > b} title={`<b>`}>{@html \"<b>\"} {a < b ? '\"' : \"'\"}</p>\n<!-- <style lang=\"scss\">x{}</style> -->\n<style lang=\"scss\" global>a{}</style>\n",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     185..211 "<style lang=\"scss\" global>"
                  content 211..214 "a{}"
                  doc     211..214 "a{}"
            "##]],
        );
    }

    #[test]
    fn astro_frontmatter() {
        check_in(
            &ASTRO,
            "---\nconst html = '<style lang=\"scss\">a{}</style>';\nconst n = a --- b; // --- not a fence\n---\n<h1>{html}</h1>\n<style lang=\"scss\">\n  h1 { color: red; }\n</style>\n",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     109..128 "<style lang=\"scss\">"
                  content 128..150 "\n  h1 { color: red; }\n"
                  doc     129..150 "  h1 { color: red; }\n"
            "##]],
        );
    }

    #[test]
    fn astro_frontmatter_after_blank_lines_and_bom() {
        check_in(
            &ASTRO,
            "\u{feff}\n\n---\n'<style lang=\"scss\">a{}</style>'\n  ---\n<style lang=\"scss\">b{}</style>",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     48..67 "<style lang=\"scss\">"
                  content 67..70 "b{}"
                  doc     67..70 "b{}"
            "##]],
        );
    }

    #[test]
    fn astro_without_frontmatter() {
        check_in(
            &ASTRO,
            "<h1>Title</h1>\n<p>---</p>\n<style lang=\"scss\">a{}</style>\n---\n",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     26..45 "<style lang=\"scss\">"
                  content 45..48 "a{}"
                  doc     45..48 "a{}"
            "##]],
        );
    }

    #[test]
    fn astro_unclosed_frontmatter_takes_the_document() {
        check_in(
            &ASTRO,
            "---\nconst a = 1;\n<style lang=\"scss\">a{}</style>\n",
            &expect![""],
        );
    }

    #[test]
    fn astro_inline_style_is_not_compiled() {
        check_in(
            &ASTRO,
            "<style is:inline lang=\"scss\">a{}</style>\n<style lang=\"scss\" IS:INLINE={true}>b{}</style>\n<style lang=\"scss\" is:global>c{}</style>\n<style lang=\"scss\" data-is:inline>d{}</style>\n",
            &expect![[r##"
                #0 Scss raw -> skipped
                  tag     0..29 "<style is:inline lang=\"scss\">"
                  content 29..32 "a{}"
                  doc     29..32 "a{}"
                #1 Scss raw -> skipped
                  tag     41..77 "<style lang=\"scss\" IS:INLINE={true}>"
                  content 77..80 "b{}"
                  doc     77..80 "b{}"
                #2 Scss -> Scss
                  tag     89..118 "<style lang=\"scss\" is:global>"
                  content 118..121 "c{}"
                  doc     118..121 "c{}"
                #3 Scss -> Scss
                  tag     130..164 "<style lang=\"scss\" data-is:inline>"
                  content 164..167 "d{}"
                  doc     164..167 "d{}"
            "##]],
        );
    }

    #[test]
    fn inline_attribute_is_astro_only() {
        check(
            r#"<style is:inline lang="scss">a{}</style>"#,
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..29 "<style is:inline lang=\"scss\">"
                  content 29..32 "a{}"
                  doc     29..32 "a{}"
            "##]],
        );
    }

    #[test]
    fn astro_multiple_blocks() {
        check_in(
            &ASTRO,
            "---\nimport A from './A.astro';\n---\n<style lang=\"scss\">a{}</style>\n<A>\n  <style lang=\"sass\">\nb\n  c: d\n  </style>\n</A>\n<style>e{}</style>\n<style lang=\"scss\" define:vars={{ accent, gap }}>f{}</style>\n",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     35..54 "<style lang=\"scss\">"
                  content 54..57 "a{}"
                  doc     54..57 "a{}"
                #1 Sass -> Sass
                  tag     72..91 "<style lang=\"sass\">"
                  content 91..103 "\nb\n  c: d\n  "
                  doc     92..103 "b\n  c: d\n  "
                #2 Css -> skipped
                  tag     117..124 "<style>"
                  content 124..127 "e{}"
                  doc     124..127 "e{}"
                #3 Scss -> Scss
                  tag     136..185 "<style lang=\"scss\" define:vars={{ accent, gap }}>"
                  content 185..188 "f{}"
                  doc     185..188 "f{}"
            "##]],
        );
    }

    #[test]
    fn astro_fence_below_the_markup_hides_nothing() {
        check_in(
            &ASTRO,
            "<style lang=\"scss\">a{}</style>\n---\n<style lang=\"scss\">b{}</style>\n---\n<style lang=\"scss\">c{}</style>\n",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     0..19 "<style lang=\"scss\">"
                  content 19..22 "a{}"
                  doc     19..22 "a{}"
                #1 Scss -> Scss
                  tag     35..54 "<style lang=\"scss\">"
                  content 54..57 "b{}"
                  doc     54..57 "b{}"
                #2 Scss -> Scss
                  tag     70..89 "<style lang=\"scss\">"
                  content 89..92 "c{}"
                  doc     89..92 "c{}"
            "##]],
        );
    }

    #[test]
    fn frontmatter_fence_is_astro_only() {
        check(
            "---\n<style lang=\"scss\">a{}</style>\n---\n",
            &expect![[r##"
                #0 Scss -> Scss
                  tag     4..23 "<style lang=\"scss\">"
                  content 23..26 "a{}"
                  doc     23..26 "a{}"
            "##]],
        );
    }

    // ── invariants ──────────────────────────────────────────────────

    /// The scanner sees a document at every keystroke: whatever prefix or suffix
    /// of a host it is given, it must not panic and must keep its ranges sane.
    #[test]
    fn every_cut_of_a_document_scans() {
        let sample = "\u{feff}---\nconst a = '<style>';\n---\n<!-- <style lang=\"scss\"> -->\n<script setup>\nconst é = \"</style>\"\n</script>\n<template><p title='é😀'>a < b</p></template>\n<style lang=\"scss\" scoped src='./é.scss' />\n<STYLE module=\"m\" lang = sass >\n.a\n  b: \"😀\"\n</STYLE >\n<style type=\"text/scss\"> \t\r\n$ключ: 1;\r\n</style>\n<style lang=scss/>\n<style = lang>x";
        let cuts = sample.char_indices().map(|(i, _)| i).chain([sample.len()]);
        for cut in cuts {
            for text in [&sample[..cut], &sample[cut..]] {
                for dialect in [&VUE, &SVELTE, &ASTRO] {
                    assert_invariants(text, &scan(text, dialect));
                }
            }
        }
    }
}

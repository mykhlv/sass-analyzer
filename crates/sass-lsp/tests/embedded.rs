//! Sass in the `<style>` blocks of a host document, through the server's own
//! binary: what goes over its stdio is all a client ever sees.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tower_lsp_server::ls_types::Uri;

// ── Harness ─────────────────────────────────────────────────────────

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("sass_embedded_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The server compares canonical paths, and a temporary directory is
        // often reached through a symlink.
        Self(dir.canonicalize().unwrap())
    }

    fn write(&self, rel: &str, text: &str) -> String {
        let path = self.0.join(rel);
        std::fs::write(&path, text).unwrap();
        file_uri(&path)
    }

    fn uri(&self, rel: &str) -> String {
        file_uri(&self.0.join(rel))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn file_uri(path: &Path) -> String {
    Uri::from_file_path(path).unwrap().to_string()
}

struct Server {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    /// Notifications read while waiting for something else.
    notifications: Vec<Value>,
}

impl Server {
    async fn start(root: &TempDir) -> Self {
        Self::start_with(root, json!({})).await
    }

    async fn start_with(root: &TempDir, settings: Value) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sass-lsp"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut server = Self {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            _child: child,
            next_id: 0,
            notifications: Vec::new(),
        };
        server
            .request(
                "initialize",
                json!({
                    "capabilities": {},
                    "rootUri": file_uri(&root.0),
                    "initializationOptions": settings,
                }),
            )
            .await;
        server.notify("initialized", json!({})).await;
        server
    }

    async fn send(&mut self, message: &Value) {
        let body = message.to_string();
        let framed = format!("Content-Length: {}\r\n\r\n{body}", body.len());
        self.stdin.write_all(framed.as_bytes()).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    async fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await;
    }

    /// The next message from the server. Whatever it is, it must name no block:
    /// the texts of these tests hold no `#style-` of their own.
    async fn read(&mut self) -> Value {
        let read = async {
            let mut length = None;
            loop {
                let mut line = String::new();
                self.stdout.read_line(&mut line).await.unwrap();
                assert!(!line.is_empty(), "the server closed its output");
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; length.unwrap()];
            self.stdout.read_exact(&mut body).await.unwrap();
            String::from_utf8(body).unwrap()
        };
        let body = tokio::time::timeout(Duration::from_secs(10), read)
            .await
            .expect("no message from the server");
        assert!(
            !body.contains("#style-"),
            "a block key left the server: {body}"
        );
        serde_json::from_str(&body).unwrap()
    }

    /// The response to a request, be it a result or an error.
    async fn respond(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await;
        loop {
            let message = self.read().await;
            if message.get("method").is_none() {
                assert_eq!(message["id"], id, "response to another request");
                return message;
            }
            if message.get("id").is_some() {
                self.send(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": null }))
                    .await;
            } else {
                self.notifications.push(message);
            }
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let response = self.respond(method, params).await;
        assert!(response.get("error").is_none(), "{method}: {response}");
        response["result"].clone()
    }

    /// The diagnostics published for `uri` under `version`; `null` is the
    /// version a closed document's are cleared under.
    async fn diagnostics(&mut self, uri: &str, version: Value) -> Value {
        let wanted = |message: &Value| {
            message["method"] == "textDocument/publishDiagnostics"
                && message["params"]["uri"] == uri
                && message["params"]["version"] == version
        };
        if let Some(at) = self.notifications.iter().position(wanted) {
            return self.notifications.remove(at)["params"]["diagnostics"].clone();
        }
        loop {
            let message = self.read().await;
            if wanted(&message) {
                return message["params"]["diagnostics"].clone();
            }
            if message.get("id").is_some() {
                self.send(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": null }))
                    .await;
            } else {
                self.notifications.push(message);
            }
        }
    }

    async fn open(&mut self, uri: &str, text: &str) -> Value {
        let language = uri.rsplit('.').next().unwrap();
        self.open_as(uri, language, text).await
    }

    async fn open_as(&mut self, uri: &str, language: &str, text: &str) -> Value {
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": { "uri": uri, "languageId": language, "version": 1, "text": text },
            }),
        )
        .await;
        self.diagnostics(uri, json!(1)).await
    }

    async fn change(&mut self, uri: &str, version: u32, text: &str) -> Value {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": [{ "text": text }],
            }),
        )
        .await;
        self.diagnostics(uri, json!(version)).await
    }

    async fn close(&mut self, uri: &str) -> Value {
        self.notify(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": uri } }),
        )
        .await;
        self.diagnostics(uri, Value::Null).await
    }
}

/// The position of byte `offset` in `text`, as LSP counts: lines from zero and
/// UTF-16 units on the line.
fn position_at(text: &str, offset: usize) -> (u64, u64) {
    let before = &text[..offset];
    let line_start = before.rfind('\n').map_or(0, |at| at + 1);
    (
        before.matches('\n').count() as u64,
        before[line_start..].encode_utf16().count() as u64,
    )
}

/// The position of the `|` in `marked`, which without it occurs once in `text`.
fn at(text: &str, marked: &str) -> (u64, u64) {
    let cursor = marked.find('|').expect("no `|` in the needle");
    let needle = marked.replace('|', "");
    let mut found = text.match_indices(&needle);
    let (start, _) = found
        .next()
        .unwrap_or_else(|| panic!("{needle:?} not found"));
    assert!(found.next().is_none(), "{needle:?} occurs more than once");
    position_at(text, start + cursor)
}

fn position((line, character): (u64, u64)) -> Value {
    json!({ "line": line, "character": character })
}

fn at_position(uri: &str, text: &str, marked: &str) -> Value {
    json!({ "textDocument": { "uri": uri }, "position": position(at(text, marked)) })
}

fn codes(diagnostics: &Value) -> Vec<&str> {
    diagnostics
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap_or("syntax"))
        .collect()
}

// ── Differential: a block answers as the same stylesheet does ───────

const TOKENS: &str = "$accent: red;\n";
const VARS: &str = "$brand: blue;\n\n@mixin ring($width) {\n  outline: $width solid;\n}\n";
const STYLES: &str = r#"@use "vars";
@use "sass:math";

$gap: 8px;

/// Doubles a length.
@function double($n, $factor: 2) {
  @return $n * $factor;
}

@mixin pad($x, $y: $gap) {
  padding: double($y) $x;
}

%reset {
  margin: 0;
}

.card {
  @extend %reset;
  @include pad(double($gap), 2px);
  @include vars.ring(1px);
  color: vars.$brand;
  width: math.div($gap, 2);
  border-color: $accent;
  content: "é😀" + $gap;
  min-width: undefined-fn(1);
}
"#;

/// A document holding [`STYLES`]: the stylesheet itself, or a host with the
/// styles in a block at `origin`.
struct Doc {
    uri: String,
    origin: (u64, u64),
}

impl Doc {
    fn to_doc(&self, (line, character): (u64, u64)) -> (u64, u64) {
        let (origin_line, origin_character) = self.origin;
        (
            line + origin_line,
            if line == 0 {
                character + origin_character
            } else {
                character
            },
        )
    }

    fn pos(&self, marked: &str) -> Value {
        position(self.to_doc(at(STYLES, marked)))
    }

    fn at(&self, marked: &str) -> Value {
        json!({ "textDocument": { "uri": self.uri }, "position": self.pos(marked) })
    }

    fn range(&self, start: &str, end: &str) -> Value {
        json!({ "start": self.pos(start), "end": self.pos(end) })
    }
}

/// What the stylesheet's answer must be for the host, were the answer right:
/// every position in the stylesheet moved by the block's origin, every mention of
/// the stylesheet replaced by the host. Positions in any other document stay.
///
/// Knows nothing of the shapes of the answers, so it holds for a field the
/// server forgot to translate as much as for one it remembered.
fn expected(answer: &Value, sheet: &Doc, host: &Doc) -> Value {
    fn names_another_document(fields: &serde_json::Map<String, Value>, sheet: &Doc) -> bool {
        ["uri", "targetUri"]
            .iter()
            .filter_map(|name| fields.get(*name)?.as_str())
            .any(|uri| uri != sheet.uri)
    }
    fn walk(value: &Value, sheet: &Doc, host: &Doc, moves: bool) -> Value {
        match value {
            Value::String(s) if *s == sheet.uri => json!(host.uri),
            Value::String(s) if s == "a.scss" => json!("A.vue"),
            Value::Object(fields) => {
                if moves
                    && fields.len() == 2
                    && let (Some(line), Some(character)) =
                        (fields.get("line"), fields.get("character"))
                {
                    return position(
                        host.to_doc((line.as_u64().unwrap(), character.as_u64().unwrap())),
                    );
                }
                let moves = moves && !names_another_document(fields, sheet);
                fields
                    .iter()
                    .map(|(name, value)| {
                        // The origin of a link lies in the requesting document.
                        if name == "originSelectionRange" {
                            return (name.clone(), walk(value, sheet, host, true));
                        }
                        // A map of edits is keyed by the document they are in.
                        if name.starts_with("file://") {
                            let ours = *name == sheet.uri;
                            let name = if ours { host.uri.clone() } else { name.clone() };
                            return (name, walk(value, sheet, host, ours));
                        }
                        (name.clone(), walk(value, sheet, host, moves))
                    })
                    .collect::<serde_json::Map<_, _>>()
                    .into()
            }
            Value::Array(items) => items
                .iter()
                .map(|item| walk(item, sheet, host, moves))
                .collect(),
            other => other.clone(),
        }
    }
    walk(answer, sheet, host, true)
}

/// Order the lists a handler builds from a hash map, which differ from run to run.
fn normalized(value: &Value) -> Value {
    match value {
        Value::Array(items) => {
            let mut items: Vec<Value> = items.iter().map(normalized).collect();
            if items.iter().all(Value::is_object) {
                items.sort_by_key(Value::to_string);
            }
            items.into()
        }
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| (name.clone(), normalized(value)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        other => other.clone(),
    }
}

/// A server with one document holding [`STYLES`] open, next to the two
/// stylesheets it refers to.
struct Session {
    server: Server,
    doc: Doc,
    diagnostics: Value,
}

impl Session {
    async fn open(root: &TempDir, name: &str, prefix: &str, suffix: &str) -> Self {
        let mut server = Server::start(root).await;
        server.open(&root.uri("_tokens.scss"), TOKENS).await;
        let text = format!("{prefix}{STYLES}{suffix}");
        let uri = root.uri(name);
        let diagnostics = server.open(&uri, &text).await;
        Self {
            server,
            doc: Doc {
                uri,
                origin: position_at(&text, prefix.len()),
            },
            diagnostics,
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.server.request(method, params).await
    }
}

/// Assert, for every kind of request, that the host answers what the stylesheet
/// does, moved to where its block is.
async fn assert_block_answers_as_the_stylesheet(prefix: &str, suffix: &str, origin: (u64, u64)) {
    let root = TempDir::new(&format!("differential_{}_{}", origin.0, origin.1));
    root.write("_tokens.scss", TOKENS);
    root.write("_vars.scss", VARS);
    let mut sheet = Session::open(&root, "a.scss", "", "").await;
    let mut host = Session::open(&root, "A.vue", prefix, suffix).await;
    assert_eq!(sheet.doc.origin, (0, 0));
    assert_eq!(host.doc.origin, origin);

    macro_rules! same {
        ($label:expr, $sheet_answer:expr, $host_answer:expr) => {{
            let (sheet_answer, host_answer): (Value, Value) = ($sheet_answer, $host_answer);
            assert!(!sheet_answer.is_null(), "{}: nothing to compare", $label);
            assert_eq!(
                normalized(&host_answer),
                normalized(&expected(&sheet_answer, &sheet.doc, &host.doc)),
                "{}\nthe stylesheet answered: {sheet_answer:#}",
                $label
            );
        }};
    }
    macro_rules! both {
        ($label:expr, $method:expr, |$doc:ident| $params:expr) => {{
            let sheet_params = {
                let $doc = &sheet.doc;
                $params
            };
            let host_params = {
                let $doc = &host.doc;
                $params
            };
            let sheet_answer = sheet.request($method, sheet_params).await;
            let host_answer = host.request($method, host_params).await;
            same!($label, sheet_answer.clone(), host_answer.clone());
            (sheet_answer, host_answer)
        }};
    }

    same!(
        "diagnostics",
        sheet.diagnostics.clone(),
        host.diagnostics.clone()
    );
    assert_eq!(
        codes(&sheet.diagnostics),
        ["undefined-variable", "undefined-function"]
    );

    for cursor in [
        "margin: 0;\n}\n\n.card {\n  @extend %reset;\n  @include pad(double($g|ap)",
        "@include pad(dou|ble($gap)",
        "color: vars.$br|and;",
        "@include vars.ri|ng(1px);",
        "\"é😀\" + $g|ap;",
        "$g|ap: 8px;",
    ] {
        both!(format!("hover at {cursor}"), "textDocument/hover", |doc| {
            doc.at(cursor)
        });
    }

    for cursor in [
        "\"é😀\" + $g|ap;",
        "color: vars.$br|and;",
        "@include pa|d(double",
        "@use \"va|rs\";",
    ] {
        both!(
            format!("definition at {cursor}"),
            "textDocument/definition",
            |doc| doc.at(cursor)
        );
    }

    for (cursor, declaration) in [
        ("$g|ap: 8px;", true),
        ("$g|ap: 8px;", false),
        ("color: vars.$br|and;", true),
    ] {
        both!(
            format!("references at {cursor}"),
            "textDocument/references",
            |doc| {
                let mut params = doc.at(cursor);
                params["context"] = json!({ "includeDeclaration": declaration });
                params
            }
        );
    }

    both!("highlights", "textDocument/documentHighlight", |doc| doc
        .at("$g|ap: 8px;"));
    both!("prepare rename", "textDocument/prepareRename", |doc| doc
        .at("width: math.div($g|ap, 2);"));

    for cursor in ["$g|ap: 8px;", "color: vars.$br|and;", "@mixin pa|d("] {
        both!(
            format!("rename at {cursor}"),
            "textDocument/rename",
            |doc| {
                let mut params = doc.at(cursor);
                params["newName"] = json!("renamed");
                params
            }
        );
    }

    for cursor in [
        "color: vars.|$brand;",
        "color: vars.$br|and;",
        "width: math.div($|gap, 2);",
        "@include |pad(double",
        "@extend %|reset;",
        "@use \"|vars\";",
    ] {
        both!(
            format!("completion at {cursor}"),
            "textDocument/completion",
            |doc| doc.at(cursor)
        );
    }

    for cursor in [
        "@include pad(double($gap), |2px);",
        "@include pad(double(|$gap)",
    ] {
        both!(
            format!("signature help at {cursor}"),
            "textDocument/signatureHelp",
            |doc| doc.at(cursor)
        );
    }

    both!("document links", "textDocument/documentLink", |doc| json!({
        "textDocument": { "uri": doc.uri },
    }));

    let whole = json!({ "start": position((0, 0)), "end": position((999, 0)) });
    let (hints, _) = both!("inlay hints", "textDocument/inlayHint", |doc| json!({
        "textDocument": { "uri": doc.uri },
        "range": whole,
    }));
    assert!(hints.as_array().unwrap().len() >= 2, "{hints}");
    both!("inlay hints of a part", "textDocument/inlayHint", |doc| {
        json!({
            "textDocument": { "uri": doc.uri },
            "range": doc.range("|.card {", "color: vars|.$brand;"),
        })
    });

    let undefined_variable = |session: &Session| {
        session
            .diagnostics
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == "undefined-variable")
            .cloned()
            .collect::<Vec<_>>()
    };
    let sheet_context = undefined_variable(&sheet);
    let host_context = undefined_variable(&host);
    let sheet_actions = sheet
        .request(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": sheet.doc.uri },
                "range": sheet.doc.range("border-color: |$accent;", "border-color: $accent|;"),
                "context": { "diagnostics": sheet_context },
            }),
        )
        .await;
    let host_actions = host
        .request(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": host.doc.uri },
                "range": host.doc.range("border-color: |$accent;", "border-color: $accent|;"),
                "context": { "diagnostics": host_context },
            }),
        )
        .await;
    assert!(
        sheet_actions[0]["title"]
            .as_str()
            .unwrap()
            .contains("@use \"tokens\""),
        "{sheet_actions}"
    );
    same!("quick fix", sheet_actions, host_actions);

    for (label, start, end) in [
        (
            "extract variable",
            "width: |math.div($gap, 2);",
            "width: math.div($gap, 2)|;",
        ),
        (
            "extract mixin",
            "|color: vars.$brand;",
            "width: math.div($gap, 2);|",
        ),
    ] {
        let (actions, _) = both!(label, "textDocument/codeAction", |doc| json!({
            "textDocument": { "uri": doc.uri },
            "range": doc.range(start, end),
            "context": { "diagnostics": [] },
        }));
        assert!(!actions.as_array().unwrap().is_empty(), "{label}");
    }

    for cursor in [
        "@function dou|ble(",
        "@include pa|d(double",
        "vars.ri|ng(1px)",
    ] {
        let (sheet_items, host_items) = both!(
            format!("call hierarchy at {cursor}"),
            "textDocument/prepareCallHierarchy",
            |doc| doc.at(cursor)
        );
        for method in ["callHierarchy/incomingCalls", "callHierarchy/outgoingCalls"] {
            let sheet_calls = sheet
                .request(method, json!({ "item": sheet_items[0] }))
                .await;
            let host_calls = host.request(method, json!({ "item": host_items[0] })).await;
            if sheet_calls.is_null() {
                assert!(host_calls.is_null(), "{method} at {cursor}: {host_calls}");
            } else {
                same!(format!("{method} at {cursor}"), sheet_calls, host_calls);
            }
        }
    }
}

#[tokio::test]
async fn block_on_its_own_lines_answers_as_the_stylesheet() {
    assert_block_answers_as_the_stylesheet(
        "<template>\n  <p>é😀</p>\n</template>\n\n<script setup>\nconst tag = '<style lang=\"scss\">'\n</script>\n\n<style lang=\"scss\" scoped>\n",
        "</style>\n",
        (9, 0),
    )
    .await;
}

#[tokio::test]
async fn block_starting_mid_line_answers_as_the_stylesheet() {
    assert_block_answers_as_the_stylesheet(
        "<template>\n  <p/>\n</template>\n<p>é😀</p><style lang=\"scss\">",
        "</style>\n<!-- <style lang=\"scss\">$x: ; </style> -->\n",
        (3, 29),
    )
    .await;
}

// ── Behaviour ───────────────────────────────────────────────────────

const POSITION_REQUESTS: [&str; 8] = [
    "textDocument/hover",
    "textDocument/definition",
    "textDocument/completion",
    "textDocument/signatureHelp",
    "textDocument/documentHighlight",
    "textDocument/prepareRename",
    "textDocument/prepareCallHierarchy",
    "textDocument/references",
];

#[tokio::test]
async fn request_outside_a_block_has_no_answer() {
    let root = TempDir::new("outside");
    let mut server = Server::start(&root).await;
    let text = "<template>\n  <p class=\"a\">$gap</p>\n</template>\n<style lang=\"scss\">\n$gap: 1px;\n.a { margin: $gap; }\n</style>\n<style>\n.b { color: red; }\n</style>\n";
    let uri = root.uri("A.vue");
    assert_eq!(server.open(&uri, text).await, json!([]));

    for cursor in [
        "<p class=\"a\">$g|ap</p>",
        "<style lang=\"sc|ss\">",
        ".b { co|lor: red; }",
    ] {
        for method in POSITION_REQUESTS {
            let mut params = at_position(&uri, text, cursor);
            if method == "textDocument/references" {
                params["context"] = json!({ "includeDeclaration": true });
            }
            assert_eq!(
                server.request(method, params).await,
                Value::Null,
                "{method} at {cursor}"
            );
        }
        let mut params = at_position(&uri, text, cursor);
        params["newName"] = json!("x");
        assert_eq!(
            server.request("textDocument/rename", params).await,
            Value::Null
        );
        let (line, character) = at(text, cursor);
        let range = json!({
            "start": position((line, character)),
            "end": position((line, character + 1)),
        });
        assert_eq!(
            server
                .request(
                    "textDocument/codeAction",
                    json!({
                        "textDocument": { "uri": uri },
                        "range": range,
                        "context": { "diagnostics": [] },
                    }),
                )
                .await,
            Value::Null,
            "code action at {cursor}"
        );
    }

    // The same requests in the block are answered.
    let hover = server
        .request(
            "textDocument/hover",
            at_position(&uri, text, ".a { margin: $g|ap; }"),
        )
        .await;
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("$gap: 1px"),
        "{hover}"
    );
}

#[tokio::test]
async fn structure_of_a_host_is_left_to_its_own_server() {
    let root = TempDir::new("structure");
    let mut server = Server::start(&root).await;
    let text =
        "<template/>\n<style lang=\"scss\">\n$gap: 1px;\n.a {\n  margin: $gap;\n}\n</style>\n";
    let uri = root.uri("A.vue");
    server.open(&uri, text).await;
    let document = json!({ "textDocument": { "uri": uri } });

    assert_eq!(
        server
            .request("textDocument/semanticTokens/full", document.clone())
            .await,
        Value::Null
    );
    assert_eq!(
        server
            .request("textDocument/documentSymbol", document.clone())
            .await,
        Value::Null
    );
    assert_eq!(
        server
            .request("textDocument/foldingRange", document.clone())
            .await,
        json!([])
    );
    assert_eq!(
        server
            .request(
                "textDocument/selectionRange",
                json!({
                    "textDocument": { "uri": uri },
                    "positions": [position(at(text, "margin: $g|ap;"))],
                }),
            )
            .await,
        Value::Null
    );

    // The same stylesheet on its own has all four.
    let sheet = root.uri("a.scss");
    server
        .open(&sheet, "$gap: 1px;\n.a {\n  margin: $gap;\n}\n")
        .await;
    let document = json!({ "textDocument": { "uri": sheet } });
    for method in [
        "textDocument/semanticTokens/full",
        "textDocument/documentSymbol",
        "textDocument/foldingRange",
    ] {
        let answer = server.request(method, document.clone()).await;
        assert!(
            !answer.is_null() && answer != json!([]),
            "{method}: {answer}"
        );
    }
}

#[tokio::test]
async fn garbage_outside_the_blocks_gives_no_diagnostics() {
    let root = TempDir::new("garbage");
    let mut server = Server::start(&root).await;
    let text = "<template>\n  <div :class=\"{ a: }\" @click=\"x(\">{{ ${ }}</div\n  <p style=\"color: $nope; {{{\">\n</template>\n<script>\nexport default { data() { return { a: `<style lang=\"scss\">$b: ;` \n</script>\n<i18n lang=\"json\">{ \"a\": $c </i18n>\n<style lang=\"scss\">\n.a { color: red; }\n</style>\n<style lang=\"less\">\n.b { .mixin(); color: @c; }\n</style>\n<style lang=\"stylus\">\n.c\n  color $d\n</style>\n<style>\n.d { color: $e; }}}\n</style>\n";
    let uri = root.uri("A.vue");
    assert_eq!(server.open(&uri, text).await, json!([]));
}

#[tokio::test]
async fn error_in_a_block_is_reported_where_it_is_in_the_host() {
    let root = TempDir::new("error");
    let mut server = Server::start(&root).await;
    let text = "<template/>\n<style lang=\"scss\">\n.a { : }\n.b { c: $nope; }\n</style>\n";
    let uri = root.uri("A.vue");
    let diagnostics = server.open(&uri, text).await;
    let diagnostics = diagnostics.as_array().unwrap();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0]["source"], "sass-analyzer");
    assert_eq!(diagnostics[0]["range"]["start"]["line"], 2);
    assert_eq!(
        diagnostics[0]["range"]["start"],
        position(at(text, ".a { : |}"))
    );
}

#[tokio::test]
async fn two_blocks_are_two_modules() {
    let root = TempDir::new("isolated");
    let mut server = Server::start(&root).await;
    let text = "<style lang=\"scss\">\n$first: 1px;\n.a { margin: $first; }\n</style>\n<template/>\n<style lang=\"scss\" scoped>\n.b { margin: $first; }\n$second: 2px;\n</style>\n";
    let uri = root.uri("A.vue");
    let diagnostics = server.open(&uri, text).await;
    assert_eq!(codes(&diagnostics), ["undefined-variable"]);
    assert_eq!(
        diagnostics[0]["range"]["start"],
        position(at(text, ".b { margin: |$first; }"))
    );

    assert_eq!(
        server
            .request(
                "textDocument/definition",
                at_position(&uri, text, ".b { margin: $fi|rst; }"),
            )
            .await,
        Value::Null
    );
    let definition = server
        .request(
            "textDocument/definition",
            at_position(&uri, text, ".a { margin: $fi|rst; }"),
        )
        .await;
    assert_eq!(definition["uri"], uri);
    assert_eq!(
        definition["range"]["start"],
        position(at(text, "|$first: 1px;"))
    );

    let mut params = at_position(&uri, text, "$fi|rst: 1px;");
    params["context"] = json!({ "includeDeclaration": false });
    let references = server.request("textDocument/references", params).await;
    assert_eq!(references.as_array().unwrap().len(), 1, "{references}");

    let completions = server
        .request(
            "textDocument/completion",
            at_position(&uri, text, ".b { margin: $|first; }"),
        )
        .await;
    let labels: Vec<&str> = completions
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["$second"]);
}

#[tokio::test]
async fn host_functions_and_scoped_selectors_are_not_flagged() {
    let root = TempDir::new("vbind");
    let mut server = Server::start(&root).await;
    let styles = ".a {\n  color: v-bind(color);\n  width: v-bind('size.width');\n  :deep(.b) { margin: 0; }\n  :slotted(p) { margin: 0; }\n  :global(.c) { margin: 0; }\n  height: nope(1);\n}\n";
    let text = format!("<template/>\n<style lang=\"scss\" scoped>\n{styles}</style>\n");
    let uri = root.uri("A.vue");
    let diagnostics = server.open(&uri, &text).await;
    assert_eq!(codes(&diagnostics), ["undefined-function"]);
    assert_eq!(diagnostics[0]["message"], "undefined function `nope`");

    // `v-bind()` is Vue's: in a stylesheet of its own it is as undefined as any.
    let diagnostics = server.open(&root.uri("a.scss"), styles).await;
    assert_eq!(
        codes(&diagnostics),
        [
            "undefined-function",
            "undefined-function",
            "undefined-function"
        ]
    );
}

#[tokio::test]
async fn closing_a_host_clears_its_diagnostics_and_its_blocks() {
    let root = TempDir::new("close");
    let mut server = Server::start(&root).await;
    let text =
        "<template/>\n<style lang=\"scss\">\n$only-here: 1px;\n.a { color: $nope; }\n</style>\n";
    let uri = root.uri("A.vue");
    assert_eq!(
        codes(&server.open(&uri, text).await),
        ["undefined-variable"]
    );
    let symbols = server
        .request("workspace/symbol", json!({ "query": "only-here" }))
        .await;
    assert_eq!(symbols[0]["location"]["uri"], uri);
    assert_eq!(
        symbols[0]["location"]["range"]["start"],
        position(at(text, "|$only-here: 1px;"))
    );

    assert_eq!(server.close(&uri).await, json!([]));
    assert_eq!(
        server
            .request("workspace/symbol", json!({ "query": "only-here" }))
            .await,
        Value::Null
    );
    assert_eq!(
        server
            .request(
                "textDocument/hover",
                at_position(&uri, text, "$only-h|ere: 1px;")
            )
            .await,
        Value::Null
    );
}

#[tokio::test]
async fn edit_outside_a_block_moves_its_diagnostics_with_it() {
    let root = TempDir::new("template_edit");
    let mut server = Server::start(&root).await;
    let block = "<style lang=\"scss\">\n$gap: 1px;\n.a { color: $nope; margin: $gap; }\n</style>\n";
    let uri = root.uri("A.vue");
    let before = format!("<template>\n  <p/>\n</template>\n{block}");
    let diagnostics = server.open(&uri, &before).await;
    assert_eq!(codes(&diagnostics), ["undefined-variable"]);
    assert_eq!(diagnostics[0]["range"]["start"]["line"], 5);

    let after = format!("<template>\n  <p>\n    more\n  </p>\n</template>\n<i/>{block}");
    let moved = server.change(&uri, 2, &after).await;
    assert_eq!(codes(&moved), ["undefined-variable"]);
    assert_eq!(
        moved[0]["range"]["start"],
        position(at(&after, ".a { color: |$nope;"))
    );
    assert_eq!(moved[0]["message"], diagnostics[0]["message"]);

    let definition = server
        .request(
            "textDocument/definition",
            at_position(&uri, &after, "margin: $g|ap; }"),
        )
        .await;
    assert_eq!(
        definition["range"]["start"],
        position(at(&after, "|$gap: 1px;"))
    );
}

#[tokio::test]
async fn edit_in_a_block_is_followed() {
    let root = TempDir::new("block_edit");
    let mut server = Server::start(&root).await;
    let uri = root.uri("A.vue");
    let host = |styles: &str| format!("<template/>\n<style lang=\"scss\">\n{styles}</style>\n");
    assert_eq!(
        codes(&server.open(&uri, &host(".a { color: $nope; }\n")).await),
        ["undefined-variable"]
    );
    assert_eq!(
        server
            .change(&uri, 2, &host("$nope: red;\n.a { color: $nope; }\n"))
            .await,
        json!([])
    );
    assert_eq!(
        codes(&server.change(&uri, 3, &host(".a { : }\n")).await),
        ["syntax"]
    );
    // No block left: nothing of it is left either.
    assert_eq!(
        server
            .change(
                &uri,
                4,
                "<template/>\n<style lang=\"less\">\n.a { : }\n</style>\n"
            )
            .await,
        json!([])
    );
}

#[tokio::test]
async fn block_inserted_above_shifts_the_keys_below() {
    let root = TempDir::new("rekey");
    let mut server = Server::start(&root).await;
    let uri = root.uri("A.vue");
    let old_block =
        "<style lang=\"scss\">\n$old: 1px;\n.a { margin: $old; color: $nope; }\n</style>\n";
    assert_eq!(
        codes(&server.open(&uri, old_block).await),
        ["undefined-variable"]
    );

    let new_block = "<style lang=\"scss\">\n$new: 2px;\n.b { margin: $new; }\n</style>\n";
    let text = format!("{new_block}{old_block}");
    let diagnostics = server.change(&uri, 2, &text).await;
    assert_eq!(codes(&diagnostics), ["undefined-variable"]);
    assert_eq!(
        diagnostics[0]["range"]["start"],
        position(at(&text, "color: |$nope; }"))
    );

    for (cursor, declaration) in [
        (".a { margin: $o|ld;", "|$old: 1px;"),
        (".b { margin: $n|ew;", "|$new: 2px;"),
    ] {
        let definition = server
            .request("textDocument/definition", at_position(&uri, &text, cursor))
            .await;
        assert_eq!(
            definition["range"]["start"],
            position(at(&text, declaration)),
            "{cursor}"
        );
    }
    let symbols = server
        .request("workspace/symbol", json!({ "query": "old" }))
        .await;
    assert_eq!(symbols.as_array().unwrap().len(), 1, "{symbols}");
    assert_eq!(
        symbols[0]["location"]["range"]["start"],
        position(at(&text, "|$old: 1px;"))
    );
}

#[tokio::test]
async fn indented_block_is_parsed_as_indented_sass() {
    let root = TempDir::new("indented");
    let mut server = Server::start(&root).await;
    let text = "<template/>\n<style lang=\"sass\">\n$gap: 1px\n=pad($x)\n  padding: $x\n.a\n  +pad($gap)\n  color: $nope\n</style>\n";
    let uri = root.uri("A.vue");
    let diagnostics = server.open(&uri, text).await;
    assert_eq!(codes(&diagnostics), ["undefined-variable"]);
    assert_eq!(
        diagnostics[0]["range"]["start"],
        position(at(text, "color: |$nope"))
    );
    let definition = server
        .request(
            "textDocument/definition",
            at_position(&uri, text, "+pa|d($gap)"),
        )
        .await;
    assert_eq!(
        definition["range"]["start"],
        position(at(text, "=|pad($x)"))
    );
}

#[tokio::test]
async fn rename_from_a_stylesheet_edits_the_blocks_of_a_host_as_one_document() {
    let root = TempDir::new("rename");
    root.write("_vars.scss", "$brand: blue;\n");
    let mut server = Server::start(&root).await;
    let vars = root.uri("_vars.scss");
    server.open(&vars, "$brand: blue;\n").await;
    let text = "<style lang=\"scss\">\n@use \"vars\";\n.a { color: vars.$brand; }\n</style>\n<template/>\n<style lang=\"scss\">@use \"vars\" as v;\n.b { color: v.$brand; }</style>\n";
    let uri = root.uri("A.vue");
    assert_eq!(server.open(&uri, text).await, json!([]));

    let mut params = at_position(&vars, "$brand: blue;\n", "$br|and");
    params["newName"] = json!("accent");
    let edit = server.request("textDocument/rename", params).await;
    let changes = edit["changes"].as_object().unwrap();
    assert_eq!(changes.len(), 2, "{edit}");
    let starts: Vec<&Value> = changes[&uri]
        .as_array()
        .unwrap()
        .iter()
        .map(|edit| &edit["range"]["start"])
        .collect();
    assert_eq!(
        starts,
        [
            &position(at(text, ".a { color: vars.$|brand; }")),
            &position(at(text, ".b { color: v.$|brand; }")),
        ]
    );

    let mut params = at_position(&vars, "$brand: blue;\n", "$br|and");
    params["context"] = json!({ "includeDeclaration": false });
    let references = server.request("textDocument/references", params).await;
    assert_eq!(references.as_array().unwrap().len(), 2, "{references}");
    assert!(
        references
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["uri"] == uri)
    );
}

#[tokio::test]
async fn quick_fix_adds_its_use_on_the_first_line_of_the_block() {
    let root = TempDir::new("auto_import");
    root.write("_tokens.scss", TOKENS);
    let mut server = Server::start(&root).await;
    server.open(&root.uri("_tokens.scss"), TOKENS).await;
    // A second host with the same name defined in a block: no stylesheet to import.
    server
        .open(
            &root.uri("Other.vue"),
            "<style lang=\"scss\">\n$accent: green;\n</style>\n",
        )
        .await;
    let text = "<template>\n  <p/>\n</template>\n<style lang=\"scss\">\n.a { color: $accent; }\n</style>\n";
    let uri = root.uri("A.vue");
    let diagnostics = server.open(&uri, text).await;
    assert_eq!(codes(&diagnostics), ["undefined-variable"]);

    let actions = server
        .request(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": uri },
                "range": diagnostics[0]["range"],
                "context": { "diagnostics": diagnostics },
            }),
        )
        .await;
    let actions: Vec<&Value> = actions
        .as_array()
        .unwrap()
        .iter()
        .filter(|action| action["kind"] == "quickfix")
        .collect();
    assert_eq!(actions.len(), 1, "{actions:?}");
    assert_eq!(
        actions[0]["title"],
        "Add `@use \"tokens\"` (tokens.$accent)"
    );
    assert_eq!(actions[0]["diagnostics"], diagnostics);
    let edits = actions[0]["edit"]["changes"][&uri].as_array().unwrap();
    assert_eq!(edits[0]["newText"], "@use \"tokens\";\n");
    assert_eq!(edits[0]["range"]["start"], position((4, 0)));
    assert_eq!(edits[0]["range"]["end"], position((4, 0)));
    assert_eq!(edits[1]["range"], diagnostics[0]["range"]);
}

#[tokio::test]
async fn unresolved_import_in_a_block_resolves_once_the_file_appears() {
    let root = TempDir::new("unresolved");
    let mut server = Server::start(&root).await;
    let text =
        "<template/>\n<style lang=\"scss\">\n@use \"late\";\n.a { color: late.$c; }\n</style>\n";
    let uri = root.uri("A.vue");
    let diagnostics = server.open(&uri, text).await;
    assert_eq!(codes(&diagnostics), ["unresolved-import"], "{diagnostics}");
    assert_eq!(
        diagnostics[0]["range"]["start"],
        position(at(text, "@use |\"late\";"))
    );

    let late = root.write("_late.scss", "$c: red;\n");
    server
        .notify(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": [{ "uri": late, "type": 1 }] }),
        )
        .await;
    // Republished for the host, under the host's version.
    loop {
        if server.diagnostics(&uri, json!(1)).await == json!([]) {
            break;
        }
    }
    let links = server
        .request(
            "textDocument/documentLink",
            json!({ "textDocument": { "uri": uri } }),
        )
        .await;
    assert_eq!(links[0]["target"], late);
    assert_eq!(
        links[0]["range"]["start"],
        position(at(text, "@use |\"late\";"))
    );
}

fn labels(completions: &Value) -> Vec<&str> {
    completions
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item["label"].as_str().unwrap())
                .collect()
        })
        .unwrap_or_default()
}

const COMPLETION_HOST: &str =
    "<template/>\n<style lang=\"scss\">\n$gap: 1px;\n.a {\n  displ\n  position: \n}\n</style>\n";

#[tokio::test]
async fn css_is_not_completed_in_a_block() {
    let root = TempDir::new("completion");
    let mut server = Server::start(&root).await;
    let uri = root.uri("A.vue");
    server.open(&uri, COMPLETION_HOST).await;

    let property = server
        .request(
            "textDocument/completion",
            at_position(&uri, COMPLETION_HOST, "  displ|\n"),
        )
        .await;
    assert_eq!(property, Value::Null);
    let value = server
        .request(
            "textDocument/completion",
            at_position(&uri, COMPLETION_HOST, "  position: |\n"),
        )
        .await;
    assert_eq!(labels(&value), ["$gap"]);

    // A stylesheet of its own has no other server to complete its CSS.
    let sheet = root.uri("a.scss");
    let styles = "$gap: 1px;\n.a {\n  displ\n  position: \n}\n";
    server.open(&sheet, styles).await;
    let property = server
        .request(
            "textDocument/completion",
            at_position(&sheet, styles, "  displ|\n"),
        )
        .await;
    assert!(labels(&property).contains(&"display"), "{property}");
    let value = server
        .request(
            "textDocument/completion",
            at_position(&sheet, styles, "  position: |\n"),
        )
        .await;
    assert!(labels(&value).contains(&"absolute"), "{value}");
    assert!(labels(&value).contains(&"$gap"), "{value}");
}

#[tokio::test]
async fn css_is_completed_in_a_block_when_the_setting_asks_for_it() {
    let root = TempDir::new("css_completion");
    let mut server =
        Server::start_with(&root, json!({ "embedded": { "cssCompletions": true } })).await;
    let uri = root.uri("A.vue");
    server.open(&uri, COMPLETION_HOST).await;

    let property = server
        .request(
            "textDocument/completion",
            at_position(&uri, COMPLETION_HOST, "  displ|\n"),
        )
        .await;
    assert!(labels(&property).contains(&"display"), "{property}");
    let value = server
        .request(
            "textDocument/completion",
            at_position(&uri, COMPLETION_HOST, "  position: |\n"),
        )
        .await;
    assert!(labels(&value).contains(&"absolute"), "{value}");
    assert!(labels(&value).contains(&"$gap"), "{value}");
}

#[tokio::test]
async fn host_of_a_language_not_served_is_left_alone() {
    let root = TempDir::new("languages");
    let mut server =
        Server::start_with(&root, json!({ "embedded": { "languages": ["svelte"] } })).await;
    let text = "<template/>\n<style lang=\"scss\">\n$gap: 1px;\n.a { color: $nope; }\n</style>\n";
    let vue = root.uri("A.vue");
    server
        .notify(
            "textDocument/didOpen",
            json!({
                "textDocument": { "uri": vue, "languageId": "vue", "version": 1, "text": text },
            }),
        )
        .await;
    let svelte = root.uri("A.svelte");
    assert_eq!(
        codes(&server.open(&svelte, text).await),
        ["undefined-variable"]
    );
    assert_eq!(
        server
            .request("textDocument/hover", at_position(&vue, text, "$g|ap: 1px;"))
            .await,
        Value::Null
    );
    assert!(
        server
            .notifications
            .iter()
            .all(|message| message["params"]["uri"] != vue),
        "a host that is not served was published: {:?}",
        server.notifications
    );

    // Served from the moment the settings say so, and no longer after.
    server
        .notify(
            "workspace/didChangeConfiguration",
            json!({ "settings": { "sass-analyzer": { "embedded": { "languages": ["vue"] } } } }),
        )
        .await;
    assert_eq!(
        codes(&server.diagnostics(&vue, json!(1)).await),
        ["undefined-variable"]
    );
    assert_eq!(server.diagnostics(&svelte, Value::Null).await, json!([]));
    assert_eq!(
        server
            .request(
                "textDocument/hover",
                at_position(&svelte, text, "$g|ap: 1px;")
            )
            .await,
        Value::Null
    );
}

#[tokio::test]
async fn untitled_host_is_known_by_its_language() {
    let root = TempDir::new("untitled");
    let mut server = Server::start(&root).await;
    let text = "<template/>\n<style lang=\"scss\">\n$gap: 1px;\n.a { color: $nope; }\n</style>\n";
    let uri = "untitled:Untitled-1";
    assert_eq!(
        codes(&server.open_as(uri, "vue", text).await),
        ["undefined-variable"]
    );
    let edited = text.replace("$nope", "$gap");
    assert_eq!(server.change(uri, 2, &edited).await, json!([]));
}

#[tokio::test]
async fn svelte_and_astro_blocks_are_found_by_their_own_rules() {
    let root = TempDir::new("dialects");
    let mut server = Server::start(&root).await;

    let svelte = "<script>let a</script>\n<div>\n  <style type=\"text/scss\">\n    .a { color: $nope; }\n  </style>\n</div>\n";
    let diagnostics = server.open(&root.uri("A.svelte"), svelte).await;
    assert_eq!(codes(&diagnostics), ["undefined-variable"]);
    assert_eq!(
        diagnostics[0]["range"]["start"],
        position(at(svelte, "color: |$nope;"))
    );

    let astro = "---\nconst tag = '<style lang=\"scss\">$x: ;</style>'\n---\n<p/>\n<style lang=\"scss\">\n.a { color: $nope; }\n</style>\n<style lang=\"scss\" is:inline>\n.b { color: v-bind(x); }\n</style>\n";
    let diagnostics = server.open(&root.uri("A.astro"), astro).await;
    assert_eq!(codes(&diagnostics), ["undefined-variable"]);
}

#[tokio::test]
async fn svelte_blocks_wherever_they_stand_and_their_scoping_selectors() {
    let root = TempDir::new("svelte");
    let mut server = Server::start(&root).await;
    let text = "<script>\n  let tag = '<style lang=\"scss\">$x: ;</style>';\n</script>\n<div>\n  <style type=\"text/scss\">\n    .nested { margin: $gap; }\n  </style>\n</div>\n<style lang=\"scss\">\n  $gap: 1px;\n  :global(body) { margin: $gap; }\n  .a :global(.b) { margin: $gap; }\n  :global {\n    .c { margin: $gap; }\n  }\n  .d { margin: $nope; }\n</style>\n";
    let uri = root.uri("A.svelte");
    let diagnostics = server.open(&uri, text).await;

    // The nested tag is a module of its own, as the top-level one is: it does
    // not see the other's variable. Nothing else is reported: not the script's
    // string, and none of the `:global` forms.
    assert_eq!(
        codes(&diagnostics),
        ["undefined-variable", "undefined-variable"]
    );
    assert_eq!(
        diagnostics[0]["range"]["start"],
        position(at(text, ".nested { margin: |$gap; }"))
    );
    assert_eq!(
        diagnostics[1]["range"]["start"],
        position(at(text, "margin: |$nope;"))
    );

    let hover = server
        .request(
            "textDocument/hover",
            at_position(&uri, text, ".c { margin: $g|ap; }"),
        )
        .await;
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("$gap: 1px"),
        "{hover}"
    );
    assert_eq!(
        server
            .request("textDocument/hover", at_position(&uri, text, "let t|ag = "),)
            .await,
        Value::Null
    );
}

#[tokio::test]
async fn astro_blocks_are_modules_and_an_inline_one_is_left_alone() {
    let root = TempDir::new("astro");
    let mut server = Server::start(&root).await;
    let text = "---\nconst tag = '<style lang=\"scss\">$x: ;</style>';\n---\n<p/>\n<style lang=\"scss\">\n$gap: 1px;\n.a { margin: $gap; }\n</style>\n<style lang=\"scss\" is:inline>\n.b { margin: $inline; : }\n</style>\n<style lang=\"scss\" is:global>\n.c { margin: $gap; }\n:global(.d) { margin: 0; }\n</style>\n";
    let uri = root.uri("A.astro");
    let diagnostics = server.open(&uri, text).await;

    // Only the last block has anything wrong: `$gap` is the first block's own.
    assert_eq!(codes(&diagnostics), ["undefined-variable"]);
    assert_eq!(
        diagnostics[0]["range"]["start"],
        position(at(text, ".c { margin: |$gap; }"))
    );

    let hover = server
        .request(
            "textDocument/hover",
            at_position(&uri, text, ".a { margin: $g|ap; }"),
        )
        .await;
    assert!(
        hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("$gap: 1px"),
        "{hover}"
    );
    for cursor in ["const t|ag = ", ".b { margin: $in|line; : }"] {
        assert_eq!(
            server
                .request("textDocument/hover", at_position(&uri, text, cursor))
                .await,
            Value::Null,
            "hover at {cursor}"
        );
    }

    // Taking `is:inline` off makes the block Sass again, under the key it had.
    let edited = text.replace(" is:inline", "");
    let diagnostics = server.change(&uri, 2, &edited).await;
    assert_eq!(codes(&diagnostics), ["syntax", "undefined-variable"]);
    assert_eq!(
        diagnostics[0]["range"]["start"],
        position(at(&edited, ".b { margin: $inline; : |}"))
    );
    assert_eq!(
        diagnostics[1]["range"]["start"],
        position(at(&edited, ".c { margin: |$gap; }"))
    );
}

// ── `src` links ─────────────────────────────────────────────────────

/// Each link as its range, the file its target ends in, and its tooltip.
fn link_summaries(links: &Value) -> Vec<(Value, String, String)> {
    links
        .as_array()
        .unwrap()
        .iter()
        .map(|link| {
            let target = link["target"].as_str().unwrap();
            (
                link["range"].clone(),
                target.rsplit('/').next().unwrap().to_owned(),
                link["tooltip"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[tokio::test]
async fn src_of_a_style_tag_links_to_the_file_it_names() {
    let root = TempDir::new("src_links");
    std::fs::create_dir(root.0.join("components")).unwrap();
    let sheet = root.write("components/a.scss", "$gap: 1px;\n");
    let shared = root.write("shared.scss", "$wide: 2px;\n");
    let plain = root.write("components/plain.css", ".p {}\n");
    let mut server = Server::start(&root).await;

    let text = "<template><p>é😀</p></template>\n<style lang=\"scss\" src=\"./a.scss\"></style>\n<i>é😀</i><style src='../shared.scss?inline' lang=\"scss\" />\n<style src=plain.css></style>\n<style lang=\"scss\" src=\"./missing.scss\"></style>\n<style lang=\"scss\" src=\"/a.scss\"></style>\n<style lang=\"scss\" src=\"some-package/a.scss\"></style>\n<style lang=\"scss\" src=\"\"></style>\n<style lang=\"scss\">\n@use \"a\";\n</style>\n";
    let uri = root.uri("components/A.vue");
    assert_eq!(server.open(&uri, text).await, json!([]));

    let links = server
        .request(
            "textDocument/documentLink",
            json!({ "textDocument": { "uri": uri } }),
        )
        .await;
    let range = |start: &str, end: &str| json!({ "start": position(at(text, start)), "end": position(at(text, end)) });
    assert_eq!(
        link_summaries(&links),
        [
            (
                range("src=\"|./a.scss", "src=\"./a.scss|\""),
                "a.scss".to_owned(),
                "./a.scss".to_owned(),
            ),
            (
                range("src='|../shared", "?inline|'"),
                "shared.scss".to_owned(),
                "../shared.scss?inline".to_owned(),
            ),
            (
                range("src=|plain.css", "src=plain.css|>"),
                "plain.css".to_owned(),
                "plain.css".to_owned(),
            ),
            (
                range("@use |\"a\";", "@use \"a\"|;"),
                "a.scss".to_owned(),
                "a".to_owned(),
            ),
        ],
        "{links}"
    );
    let targets: Vec<&str> = links
        .as_array()
        .unwrap()
        .iter()
        .map(|link| link["target"].as_str().unwrap())
        .collect();
    assert_eq!(targets, [&sheet, &shared, &plain, &sheet]);

    // A host with nothing but a `src` has its link too, and loses it with the tag.
    let only = "<style lang=\"scss\" src=\"./a.scss\"></style>\n";
    assert_eq!(server.change(&uri, 2, only).await, json!([]));
    let links = server
        .request(
            "textDocument/documentLink",
            json!({ "textDocument": { "uri": uri } }),
        )
        .await;
    assert_eq!(link_summaries(&links).len(), 1, "{links}");
    assert_eq!(server.change(&uri, 3, "<template/>\n").await, json!([]));
    assert_eq!(
        server
            .request(
                "textDocument/documentLink",
                json!({ "textDocument": { "uri": uri } }),
            )
            .await,
        Value::Null
    );
}

// ── Hosts on disk ───────────────────────────────────────────────────

impl Server {
    async fn watched(&mut self, uri: &str, kind: u32) {
        self.notify(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": [{ "uri": uri, "type": kind }] }),
        )
        .await;
    }

    /// The message a progress report ends with, once it does.
    async fn progress_end(&mut self) -> String {
        let ended = |message: &Value| {
            message["method"] == "$/progress" && message["params"]["value"]["kind"] == "end"
        };
        loop {
            if let Some(at) = self.notifications.iter().position(ended) {
                let message = self.notifications.remove(at);
                return message["params"]["value"]["message"]
                    .as_str()
                    .unwrap()
                    .to_owned();
            }
            let message = self.read().await;
            if message.get("id").is_some() {
                self.send(&json!({ "jsonrpc": "2.0", "id": message["id"], "result": null }))
                    .await;
            } else {
                self.notifications.push(message);
            }
        }
    }

    /// The workspace symbols named `query`, asked for until `settled` holds of
    /// them: a watcher event is handled some time after it is sent.
    async fn symbols_once(&mut self, query: &str, settled: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..200 {
            let symbols = self
                .request("workspace/symbol", json!({ "query": query }))
                .await;
            if settled(&symbols) {
                return symbols;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the symbols of {query:?} did not settle");
    }
}

const CREATED: u32 = 1;
const CHANGED: u32 = 2;
const DELETED: u32 = 3;

const DISK_HOST: &str = "<template>\n  <p/>\n</template>\n<style lang=\"scss\">\n@use \"vars\";\n$on-disk: 1px;\n.a { color: vars.$brand; }\n</style>\n";

#[tokio::test]
async fn host_on_disk_is_a_module_without_being_opened() {
    let root = TempDir::new("disk_module");
    root.write("_vars.scss", "$brand: blue;\n");
    let uri = root.write("A.vue", DISK_HOST);
    let mut server = Server::start(&root).await;
    server.watched(&uri, CREATED).await;

    let symbols = server.symbols_once("on-disk", |s| !s.is_null()).await;
    assert_eq!(symbols.as_array().unwrap().len(), 1, "{symbols}");
    assert_eq!(symbols[0]["location"]["uri"], uri);
    assert_eq!(
        symbols[0]["location"]["range"]["start"],
        position(at(DISK_HOST, "|$on-disk: 1px;"))
    );

    let vars = root.uri("_vars.scss");
    server.open(&vars, "$brand: blue;\n").await;
    let mut params = at_position(&vars, "$brand: blue;\n", "$br|and");
    params["context"] = json!({ "includeDeclaration": false });
    let references = server.request("textDocument/references", params).await;
    assert_eq!(references.as_array().unwrap().len(), 1, "{references}");
    assert_eq!(references[0]["uri"], uri);
    assert_eq!(
        references[0]["range"]["start"],
        position(at(DISK_HOST, "vars.|$brand;"))
    );
    assert!(
        server
            .notifications
            .iter()
            .all(|message| message["params"]["uri"] != uri),
        "a host that is not open was published: {:?}",
        server.notifications
    );
}

#[tokio::test]
async fn check_workspace_checks_the_hosts_on_disk() {
    let root = TempDir::new("disk_check");
    root.write("_vars.scss", "$brand: blue;\n");
    let text = "<template/>\n<style lang=\"scss\">\n@use \"vars\";\n$checked: vars.$brand;\n.a { color: $nope; width: v-bind(w); }\n</style>\n<style lang=\"sass\">\n.b\n  color: $nope-either\n</style>\n";
    let uri = root.write("A.vue", text);
    let plain = root.write(
        "Plain.vue",
        "<template/>\n<style>.css { color: $x }</style>\n",
    );
    let unserved = root.write(
        "B.svelte",
        "<style lang=\"scss\">.a { color: $nope; }</style>\n",
    );
    let mut server = Server::start_with(
        &root,
        json!({ "embedded": { "languages": ["vue", "astro"] } }),
    )
    .await;

    server
        .request(
            "workspace/executeCommand",
            json!({ "command": "sass-analyzer.checkWorkspace" }),
        )
        .await;
    let diagnostics = server.diagnostics(&uri, Value::Null).await;
    assert_eq!(
        codes(&diagnostics),
        ["undefined-variable", "undefined-variable"],
        "{diagnostics}"
    );
    assert_eq!(
        diagnostics[0]["range"]["start"],
        position(at(text, "color: |$nope;"))
    );
    assert_eq!(
        diagnostics[1]["range"]["start"],
        position(at(text, "color: |$nope-either"))
    );
    let report = server.progress_end().await;
    assert_eq!(report, "Checked 3 files — 2 diagnostics in 1 files");
    let symbols = server.symbols_once("checked", |s| !s.is_null()).await;
    assert_eq!(symbols[0]["location"]["uri"], uri);
    assert!(
        server.notifications.iter().all(|message| {
            message["params"]["uri"] != plain && message["params"]["uri"] != unserved
        }),
        "a host with no Sass block that is served was published: {:?}",
        server.notifications
    );
}

#[tokio::test]
async fn changed_host_on_disk_is_indexed_again() {
    let root = TempDir::new("disk_change");
    root.write("_vars.scss", "$brand: blue;\n");
    let uri = root.write("A.vue", DISK_HOST);
    let mut server = Server::start(&root).await;
    server.watched(&uri, CREATED).await;
    server.symbols_once("on-disk", |s| !s.is_null()).await;

    let changed = "<style lang=\"scss\">$other: 1;</style>\n<template/>\n<style lang=\"scss\">\n$moved-on-disk: 2px;\n</style>\n";
    root.write("A.vue", changed);
    server.watched(&uri, CHANGED).await;
    let symbols = server.symbols_once("moved-on-disk", |s| !s.is_null()).await;
    assert_eq!(symbols.as_array().unwrap().len(), 1, "{symbols}");
    assert_eq!(symbols[0]["location"]["uri"], uri);
    assert_eq!(
        symbols[0]["location"]["range"]["start"],
        position(at(changed, "|$moved-on-disk: 2px;"))
    );
    assert_eq!(
        server
            .request("workspace/symbol", json!({ "query": "other" }))
            .await[0]["location"]["range"]["start"],
        position(at(changed, "|$other: 1;"))
    );
}

#[tokio::test]
async fn deleted_host_on_disk_leaves_the_workspace() {
    let root = TempDir::new("disk_delete");
    root.write("_vars.scss", "$brand: blue;\n");
    let uri = root.write("A.vue", DISK_HOST);
    let mut server = Server::start(&root).await;
    server.watched(&uri, CREATED).await;
    server.symbols_once("on-disk", |s| !s.is_null()).await;

    std::fs::remove_file(root.0.join("A.vue")).unwrap();
    server.watched(&uri, DELETED).await;
    server.symbols_once("on-disk", Value::is_null).await;

    let vars = root.uri("_vars.scss");
    server.open(&vars, "$brand: blue;\n").await;
    let mut params = at_position(&vars, "$brand: blue;\n", "$br|and");
    params["context"] = json!({ "includeDeclaration": false });
    let references = server.request("textDocument/references", params).await;
    assert!(
        references.as_array().is_none_or(Vec::is_empty),
        "{references}"
    );
}

#[tokio::test]
async fn open_host_is_untouched_by_its_file_and_returns_to_it_when_closed() {
    let root = TempDir::new("disk_open");
    let uri = root.write("A.vue", "<style lang=\"scss\">$saved: 1;</style>\n");
    let mut server = Server::start(&root).await;
    server.watched(&uri, CREATED).await;
    server.symbols_once("saved", |s| !s.is_null()).await;

    let edited = "<template/>\n<style lang=\"scss\">\n$unsaved: 1;\n</style>\n";
    assert_eq!(server.open(&uri, edited).await, json!([]));
    server.watched(&uri, CHANGED).await;
    let symbols = server.symbols_once("saved", |s| !s.is_null()).await;
    assert_eq!(symbols.as_array().unwrap().len(), 1, "{symbols}");
    assert_eq!(symbols[0]["name"], "unsaved");

    assert_eq!(server.close(&uri).await, json!([]));
    let symbols = server
        .symbols_once("saved", |s| s[0]["name"] == "saved")
        .await;
    assert_eq!(symbols.as_array().unwrap().len(), 1, "{symbols}");
    assert_eq!(symbols[0]["location"]["uri"], uri);
}

#[tokio::test]
async fn stylesheet_changed_on_disk_republishes_the_host_that_imports_it() {
    let root = TempDir::new("disk_dependency");
    let vars = root.write("_vars.scss", "$brand: blue;\n");
    let mut server = Server::start(&root).await;
    let text = "<template/>\n<style lang=\"scss\">\n@use \"vars\" as *;\n.a { color: $brand; }\n</style>\n<style lang=\"scss\">\n@use \"vars\" as *;\n.b { width: $brand; }\n</style>\n";
    let uri = root.uri("A.vue");
    assert_eq!(server.open(&uri, text).await, json!([]));

    root.write("_vars.scss", "$renamed: blue;\n");
    server.watched(&vars, CHANGED).await;
    // Once for both of its blocks, under the host's version.
    let diagnostics = server.diagnostics(&uri, json!(1)).await;
    assert_eq!(
        codes(&diagnostics),
        ["undefined-variable", "undefined-variable"],
        "{diagnostics}"
    );
    assert_eq!(
        diagnostics[0]["range"]["start"],
        position(at(text, ".a { color: |$brand; }"))
    );
    assert_eq!(
        diagnostics[1]["range"]["start"],
        position(at(text, ".b { width: |$brand; }"))
    );

    root.write("_vars.scss", "$brand: red;\n");
    server.watched(&vars, CHANGED).await;
    assert_eq!(server.diagnostics(&uri, json!(1)).await, json!([]));
}

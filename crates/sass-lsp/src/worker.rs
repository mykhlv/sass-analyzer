use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use sass_parser::line_index::LineIndex;
use sass_parser::syntax::{GreenNode, SyntaxNode};
use sass_parser::text_range::TextRange;
use tokio::sync::mpsc;
use tower_lsp_server::Client;
use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity, Uri};

use crate::config::RuntimeConfig;
use crate::convert::text_range_to_lsp;
use crate::diagnostics;
use crate::embedded::boundary::{self, sealed};
use crate::embedded::host::{self, BlockSlot, DiskBlock, Reconciled};
use crate::embedded::{self, HostDialect, HostEntry, HostIndex};
use crate::symbols;
use crate::syntax::Syntax;
use crate::workspace;
use crate::{DocumentState, ExternalEvent, IncrementalEdit, Task};

#[allow(clippy::case_sensitive_file_extension_comparisons)]
pub(crate) fn is_sass_file(uri: &Uri) -> bool {
    // Extract the path component before the query/fragment, then check extension.
    // Case-sensitive intentionally — matches filesystem behavior on Linux and
    // is consistent with collect_sass_recursive / check_workspace.
    let s = uri.as_str();
    let path_end = s.find(['?', '#']).unwrap_or(s.len());
    s[..path_end].ends_with(".sass")
}

/// Whether `uri` names a plain CSS file, which an import may load but which is no
/// Sass module of its own. In any case, as the watcher's `**/*.css` may match on a
/// case-insensitive file system: `Foo.CSS` is no Sass module either. An import URL's
/// `.css` is matched case-sensitively, as Dart Sass does, by the resolver.
pub(crate) fn is_css_file(uri: &Uri) -> bool {
    let s = uri.as_str();
    let path = &s[..s.find(['?', '#']).unwrap_or(s.len())];
    path.len() >= 4 && path.as_bytes()[path.len() - 4..].eq_ignore_ascii_case(b".css")
}

#[cfg(test)]
thread_local! {
    static PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many documents this thread has parsed in full.
#[cfg(test)]
pub(crate) fn parse_count() -> usize {
    PARSES.with(std::cell::Cell::get)
}

pub(crate) fn parse_document(
    text: &str,
    syntax: Syntax,
) -> Option<(GreenNode, Vec<(String, TextRange)>)> {
    #[cfg(test)]
    PARSES.with(|parses| parses.set(parses.get() + 1));
    std::panic::catch_unwind(AssertUnwindSafe(|| syntax.parse(text))).ok()
}

pub(crate) fn try_incremental_or_full(
    incremental: Option<IncrementalEdit>,
    text: &str,
    syntax: Syntax,
) -> Option<(GreenNode, Vec<(String, TextRange)>)> {
    // Incremental reparse uses the SCSS lexer internally, so it's not
    // compatible with indented Sass files — always do a full reparse.
    if syntax == Syntax::Scss
        && let Some(inc) = incremental
    {
        let result = sass_parser::reparse::incremental_reparse(
            &inc.old_green,
            &inc.old_errors,
            &inc.edit,
            text,
        );
        if let Some(result) = result {
            tracing::debug!("incremental reparse");
            return Some(result);
        }
        tracing::debug!("incremental reparse fell back");
    }
    parse_document(text, syntax)
}

pub(crate) fn errors_to_diagnostics(
    errors: &[(String, TextRange)],
    line_index: &LineIndex,
    source: &str,
) -> Vec<Diagnostic> {
    errors
        .iter()
        .map(|(msg, range)| Diagnostic {
            range: text_range_to_lsp(*range, line_index, source),
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some("sass-analyzer".to_owned()),
            message: msg.clone(),
            ..Diagnostic::default()
        })
        .collect()
}

fn semantic_to_lsp(
    items: Vec<diagnostics::SemanticDiagnostic>,
    line_index: &LineIndex,
    source: &str,
) -> Vec<Diagnostic> {
    items
        .into_iter()
        .map(|d| Diagnostic {
            range: text_range_to_lsp(d.range, line_index, source),
            severity: Some(d.severity),
            source: Some("sass-analyzer".to_owned()),
            code: Some(tower_lsp_server::ls_types::NumberOrString::String(
                d.code.to_owned(),
            )),
            message: d.message,
            data: d.data,
            ..Diagnostic::default()
        })
        .collect()
}

/// Parse `text` as `version` of `uri`, index it and store it as the document's
/// state. Returns the diagnostics to publish, or `None` when the parse failed or
/// a newer version of the document is already stored.
fn apply_parse(
    documents: &DashMap<Uri, DocumentState>,
    module_graph: &workspace::ModuleGraph,
    uri: &Uri,
    version: i32,
    text: String,
    incremental: Option<IncrementalEdit>,
) -> Option<Vec<Diagnostic>> {
    let syntax = match documents.get(uri) {
        Some(stored) if stored.version > version => return None,
        Some(stored) => stored.syntax,
        None => Syntax::from_uri(uri),
    };
    let Some((green, errors)) = try_incremental_or_full(incremental, &text, syntax) else {
        tracing::error!(?uri, "parser panic");
        return None;
    };
    let line_index = LineIndex::new(&text);
    let mut all_diagnostics = errors_to_diagnostics(&errors, &line_index, &text);
    let file_symbols = {
        let root = SyntaxNode::new_root(green.clone());
        Arc::new(symbols::collect_symbols(&root))
    };

    module_graph.index_file(
        uri,
        syntax,
        green.clone(),
        file_symbols.clone(),
        line_index.clone(),
        text.clone(),
    );

    let semantic = diagnostics::check_file(
        uri,
        syntax,
        &file_symbols,
        module_graph,
        &green,
        !errors.is_empty(),
        &[],
    );
    all_diagnostics.extend(semantic_to_lsp(semantic, &line_index, &text));

    let state = DocumentState {
        version,
        syntax,
        text,
        green,
        errors,
        line_index,
        symbols: file_symbols,
    };
    // Re-checked under the entry guard: only the worker indexes, but `did_open`
    // stores a document state of its own.
    let entry = documents.entry(uri.clone());
    if let Entry::Occupied(stored) = &entry
        && stored.get().version > version
    {
        return None;
    }
    entry.insert(state);
    Some(all_diagnostics)
}

/// Which blocks of a host to index in the module graph and check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    /// None: the states are stored for the handlers to read at once, and a later
    /// call indexes them. Indexing reads the disk, which a handler must not.
    Later,
    /// Those not checked yet: the new, the changed and the re-keyed.
    Unchecked,
    /// Every one, as when the settings that imports resolve by have changed.
    All,
}

/// Make the blocks of the host `uri` those of `text`, its version `version`.
/// Returns the host's diagnostics, or `None` when a newer version is already
/// stored.
///
/// A block whose text did not change is not parsed, and one that was checked
/// before is not indexed or checked again unless `check` asks for it: its
/// diagnostics are those kept in its slot, in the place the block has now.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_host_parse(
    documents: &DashMap<Uri, DocumentState>,
    hosts: &HostIndex,
    module_graph: &workspace::ModuleGraph,
    uri: &Uri,
    version: i32,
    text: &str,
    dialect: &'static HostDialect,
    check: Check,
) -> Option<Vec<Diagnostic>> {
    // Cloned, so that no guard on `hosts` is held while `documents` is read.
    let prev = hosts.get(uri).map(|entry| entry.clone());
    if prev
        .as_ref()
        .and_then(|entry| entry.version)
        .is_some_and(|stored| stored > version)
    {
        return None;
    }
    let Reconciled {
        mut blocks,
        installs,
        removed,
        src_links,
    } = embedded::reconcile(uri, version, prev.as_ref(), documents, text, dialect);

    for key in &removed {
        documents.remove(key);
        module_graph.remove_file(key);
    }
    for (key, state) in installs {
        documents.insert(key, state);
    }
    if check != Check::Later {
        for slot in &mut blocks {
            if check == Check::Unchecked
                && slot.diagnostics.is_some()
                && module_graph.contains(&slot.key)
            {
                continue;
            }
            let Some(doc) = documents.get(&slot.key) else {
                continue;
            };
            module_graph.index_file(
                &slot.key,
                doc.syntax,
                doc.green.clone(),
                doc.symbols.clone(),
                doc.line_index.clone(),
                doc.text.clone(),
            );
            slot.diagnostics = Some(document_diagnostics(
                &slot.key,
                &doc,
                module_graph,
                dialect.host_functions,
            ));
        }
    }
    let diagnostics = boundary::host_diagnostics(uri, &blocks);
    hosts.insert(
        uri.clone(),
        HostEntry {
            version: Some(version),
            dialect,
            blocks,
            src_links,
        },
    );
    Some(diagnostics)
}

/// Forget a closed host and its blocks. Nothing can import a block, so unlike a
/// closed stylesheet it leaves the module graph too. Returns whether `uri` was a
/// host.
fn close_host(
    documents: &DashMap<Uri, DocumentState>,
    hosts: &HostIndex,
    module_graph: &workspace::ModuleGraph,
    uri: &Uri,
) -> bool {
    let Some((_, entry)) = hosts.remove(uri) else {
        return false;
    };
    for slot in entry.blocks {
        documents.remove(&slot.key);
        module_graph.remove_file(&slot.key);
    }
    true
}

/// Whether the host `uri` is open in the editor, whose text then wins over the
/// disk's.
fn is_open_host(hosts: &HostIndex, uri: &Uri) -> bool {
    hosts.get(uri).is_some_and(|entry| entry.version.is_some())
}

/// Index the Sass blocks of the host `uri` from its text on disk, as a stylesheet
/// that is not open is indexed: into the module graph alone, with the places of
/// the blocks kept in `hosts` for answers that name them.
///
/// Returns the blocks, for the caller to check once all it indexes is in, or
/// `None` when the host was left as it was: it is open, its language is not
/// served, it cannot be read, or it has no Sass block and had none.
fn index_disk_host(
    hosts: &HostIndex,
    module_graph: &workspace::ModuleGraph,
    runtime_config: &RuntimeConfig,
    uri: &Uri,
    path: &Path,
    dialect: &'static HostDialect,
) -> Option<Vec<DiskBlock>> {
    if is_open_host(hosts, uri) || !runtime_config.serves_embedded(dialect.language_ids) {
        return None;
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => {
            tracing::warn!("failed to read {}: {e}", path.display());
            return None;
        }
    };
    if text.len() > runtime_config.max_file_size() {
        return None;
    }
    let (blocks, src_links) = host::scan_disk(uri, &text, dialect);
    let entry = HostEntry {
        version: None,
        dialect,
        blocks: blocks.iter().map(|block| block.slot.clone()).collect(),
        src_links,
    };
    // Under the entry guard: the host may have been opened since the check above.
    let prev = match hosts.entry(uri.clone()) {
        Entry::Occupied(open) if open.get().version.is_some() => return None,
        Entry::Occupied(stored) if blocks.is_empty() => Some(stored.remove()),
        Entry::Occupied(mut stored) => Some(stored.insert(entry)),
        Entry::Vacant(_) if blocks.is_empty() => return None,
        Entry::Vacant(vacant) => {
            vacant.insert(entry);
            None
        }
    };
    for slot in prev.iter().flat_map(|entry| &entry.blocks) {
        if blocks.iter().all(|block| block.slot.key != slot.key) {
            module_graph.remove_file(&slot.key);
        }
    }
    for DiskBlock { slot, state } in &blocks {
        module_graph.index_file(
            &slot.key,
            state.syntax,
            state.green.clone(),
            state.symbols.clone(),
            state.line_index.clone(),
            state.text.clone(),
        );
    }
    Some(blocks)
}

/// Forget a host indexed from disk and its blocks; one that is open stays.
fn remove_disk_host(hosts: &HostIndex, module_graph: &workspace::ModuleGraph, uri: &Uri) {
    let Some((_, entry)) = hosts.remove_if(uri, |_, entry| entry.version.is_none()) else {
        return;
    };
    for slot in entry.blocks {
        module_graph.remove_file(&slot.key);
    }
}

/// The diagnostics of a host that is not open, in the host's positions.
fn disk_host_diagnostics(
    uri: &Uri,
    dialect: &HostDialect,
    blocks: Vec<DiskBlock>,
    module_graph: &workspace::ModuleGraph,
) -> Vec<Diagnostic> {
    let slots: Vec<BlockSlot> = blocks
        .into_iter()
        .map(|DiskBlock { mut slot, state }| {
            slot.diagnostics = Some(document_diagnostics(
                &slot.key,
                &state,
                module_graph,
                dialect.host_functions,
            ));
            slot
        })
        .collect();
    boundary::host_diagnostics(uri, &slots)
}

/// Publishes the diagnostics of open documents. Those of a block are kept in its
/// slot instead, and its host is published once, when everything is in.
struct Outbox<'a> {
    client: &'a Client,
    hosts: &'a HostIndex,
    touched_hosts: Vec<Uri>,
}

impl<'a> Outbox<'a> {
    fn new(client: &'a Client, hosts: &'a HostIndex) -> Self {
        Self {
            client,
            hosts,
            touched_hosts: Vec::new(),
        }
    }

    async fn publish(&mut self, uri: Uri, diagnostics: Vec<Diagnostic>, version: i32) {
        let Some((host, _)) = embedded::key::split(&uri) else {
            publish(self.client, uri, diagnostics, Some(version)).await;
            return;
        };
        if let Some(mut entry) = self.hosts.get_mut(&host)
            && let Some(slot) = entry.blocks.iter_mut().find(|slot| slot.key == uri)
        {
            slot.diagnostics = Some(diagnostics);
            if !self.touched_hosts.contains(&host) {
                self.touched_hosts.push(host);
            }
        }
    }

    /// Publish the hosts whose blocks were published. Returns whether any was.
    async fn flush(self) -> bool {
        let mut published = false;
        for host in self.touched_hosts {
            // Computed with the guard released before publishing.
            let Some((diagnostics, version)) = self.hosts.get(&host).map(|entry| {
                (
                    boundary::host_diagnostics(&host, &entry.blocks),
                    entry.version,
                )
            }) else {
                continue;
            };
            publish(self.client, host, diagnostics, version).await;
            published = true;
        }
        published
    }
}

/// The one way diagnostics leave the worker: under the URI of a document a client
/// knows, never a block's.
async fn publish(client: &Client, uri: Uri, diagnostics: Vec<Diagnostic>, version: Option<i32>) {
    debug_assert!(
        !embedded::key::is_block_key(&uri),
        "diagnostics published under a block key: {uri:?}"
    );
    client
        .publish_diagnostics(uri, sealed(diagnostics), version)
        .await;
}

/// Index the on-disk text of `uri` after a file-watcher event. Returns whether
/// the module graph changed.
///
/// The handler skips open files, but the file may have been opened since: the
/// editor's text then wins over the disk's.
fn apply_external_change(
    documents: &DashMap<Uri, DocumentState>,
    module_graph: &workspace::ModuleGraph,
    runtime_config: &RuntimeConfig,
    uri: &Uri,
    path: &Path,
) -> bool {
    if documents.contains_key(uri) {
        return false;
    }
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!("failed to read {}: {e}", path.display());
            return false;
        }
    };
    if text.len() > runtime_config.max_file_size() {
        return false;
    }
    let syntax = Syntax::from_uri(uri);
    let Some((green, _errors)) = parse_document(&text, syntax) else {
        return false;
    };
    let line_index = LineIndex::new(&text);
    let file_symbols = {
        let root = SyntaxNode::new_root(green.clone());
        Arc::new(symbols::collect_symbols(&root))
    };
    module_graph.index_file(uri, syntax, green, file_symbols, line_index, text);
    true
}

/// Drop `uri` from the module graph after a file-watcher delete event, unless it
/// has been opened since the handler checked. Returns whether the module graph
/// changed.
fn apply_external_delete(
    documents: &DashMap<Uri, DocumentState>,
    module_graph: &workspace::ModuleGraph,
    uri: &Uri,
) -> bool {
    if documents.contains_key(uri) {
        return false;
    }
    module_graph.remove_file(uri);
    true
}

struct PendingParse {
    version: i32,
    text: String,
    incremental: Option<IncrementalEdit>,
    host: Option<&'static HostDialect>,
    recheck: bool,
}

pub(crate) async fn run_worker(
    mut rx: mpsc::UnboundedReceiver<Task>,
    client: Client,
    documents: Arc<DashMap<Uri, DocumentState>>,
    hosts: Arc<HostIndex>,
    module_graph: Arc<workspace::ModuleGraph>,
    runtime_config: Arc<RuntimeConfig>,
) {
    let mut pending: HashMap<Uri, PendingParse> = HashMap::new();
    let sleep = tokio::time::sleep(Duration::from_millis(runtime_config.debounce_ms()));
    tokio::pin!(sleep);
    let mut has_pending = false;

    loop {
        tokio::select! {
            task = rx.recv() => {
                let Some(task) = task else { break };
                match task {
                    Task::Parse { uri, version, text, incremental, host, recheck } => {
                        // If a previous edit is already pending, the old green is
                        // stale — discard incremental info and fall back to full parse.
                        let previous = pending.get(&uri);
                        let incremental = if previous.is_some() { None } else { incremental };
                        let recheck = recheck || previous.is_some_and(|parse| parse.recheck);
                        pending.insert(
                            uri,
                            PendingParse { version, text, incremental, host, recheck },
                        );
                        let debounce = Duration::from_millis(runtime_config.debounce_ms());
                        sleep.as_mut().reset(tokio::time::Instant::now() + debounce);
                        has_pending = true;
                    }
                    Task::Close { uri } => {
                        pending.remove(&uri);
                        if close_host(&documents, &hosts, &module_graph, &uri) {
                            // What the editor held is gone; what the disk holds is
                            // indexed as for any host that is not open.
                            if let Some(dialect) = embedded::dialect_for(&uri, None)
                                && let Some(path) = workspace::uri_to_path(&uri)
                            {
                                index_disk_host(
                                    &hosts, &module_graph, &runtime_config, &uri, &path,
                                    dialect,
                                );
                            }
                        } else {
                            // Don't remove from module_graph: the file may still be a
                            // dependency of other files (indexed via index_dependency).
                            // VS Code sends didClose for peek previews after
                            // go-to-definition, which would destroy indexed dependencies.
                            documents.remove(&uri);
                        }
                        publish(&client, uri, vec![], None).await;
                    }
                    Task::External { events } => {
                        apply_external_events(
                            &documents, &hosts, &module_graph, &runtime_config, &client,
                            events,
                        ).await;
                    }
                    Task::CheckWorkspace { root } => {
                        check_workspace(
                            &root, &client, &documents, &hosts, &module_graph,
                            &runtime_config,
                        ).await;
                    }
                }
            }
            () = &mut sleep, if has_pending => {
                let mut new_uris = Vec::new();
                for (uri, parse) in pending.drain() {
                    let PendingParse { version, text, incremental, host, recheck } = parse;
                    if let Some(dialect) = host {
                        let check = if recheck { Check::All } else { Check::Unchecked };
                        if let Some(diagnostics) = apply_host_parse(
                            &documents, &hosts, &module_graph, &uri, version, &text, dialect,
                            check,
                        ) {
                            publish(&client, uri, diagnostics, Some(version)).await;
                        }
                        continue;
                    }
                    let is_new = !module_graph.contains(&uri);
                    if let Some(diagnostics) = apply_parse(
                        &documents, &module_graph, &uri, version, text, incremental,
                    ) {
                        if is_new {
                            new_uris.push(uri.clone());
                        }
                        publish(&client, uri, diagnostics, Some(version)).await;
                    }
                }
                // A file opened in the editor before the watcher reports it never
                // reaches apply_external_events, so a new one is checked against the
                // unresolved imports here.
                if !new_uris.is_empty() {
                    let targets =
                        documents_with_unresolved_imports(&documents, &module_graph, &new_uris);
                    refresh_documents(
                        &module_graph, &documents, &hosts, &client, targets, true,
                    ).await;
                }
                // Tell VS Code to re-request semantic tokens for all open editors.
                // Without this, tokens requested before parsing finishes get a null
                // response and are never refreshed.  Fire-and-forget so the
                // worker loop is never blocked by a slow or absent client.
                {
                    let c = client.clone();
                    tokio::spawn(async move { let _ = c.semantic_tokens_refresh().await; });
                }
                has_pending = false;
            }
        }
    }
}

/// Apply one batch of file-watcher events, then re-check the open documents they
/// affect, each once however many of the events affect it.
///
/// Importers of a changed file may now resolve its members differently, and are
/// re-published. A new file may also be the one an unresolved import looked for,
/// and a deleted one may be what an import loaded, so their importers and the
/// documents with unresolved imports are indexed again first. A change to a known
/// file cannot make an import resolve.
///
/// A host that is not open has its blocks indexed again, or dropped with it.
/// Nothing imports a block, so no other document is affected.
async fn apply_external_events(
    documents: &DashMap<Uri, DocumentState>,
    hosts: &HostIndex,
    module_graph: &workspace::ModuleGraph,
    runtime_config: &RuntimeConfig,
    client: &Client,
    events: Vec<ExternalEvent>,
) {
    let mut reindex = Vec::new();
    let mut republish = Vec::new();
    let mut new_uris = Vec::new();
    for event in events {
        match event {
            ExternalEvent::Changed { uri, path } => {
                if let Some(dialect) = embedded::dialect_for(&uri, None) {
                    index_disk_host(hosts, module_graph, runtime_config, &uri, &path, dialect);
                    continue;
                }
                let is_new = !module_graph.contains(&uri);
                if apply_external_change(documents, module_graph, runtime_config, &uri, &path) {
                    if is_new {
                        reindex.extend(module_graph.dependents_of(&uri));
                        new_uris.push(uri);
                    } else {
                        republish.extend(module_graph.dependents_of(&uri));
                    }
                }
            }
            ExternalEvent::CssCreated { uri } => new_uris.push(uri),
            ExternalEvent::Deleted { uri } => {
                if embedded::dialect_for(&uri, None).is_some() {
                    remove_disk_host(hosts, module_graph, &uri);
                    continue;
                }
                let dependents = module_graph.dependents_of(&uri);
                if apply_external_delete(documents, module_graph, &uri) {
                    reindex.extend(dependents);
                }
            }
        }
    }
    if !new_uris.is_empty() {
        reindex.extend(documents_with_unresolved_imports(
            documents,
            module_graph,
            &new_uris,
        ));
    }
    republish.retain(|uri| !reindex.contains(uri));
    refresh_documents(module_graph, documents, hosts, client, reindex, true).await;
    refresh_documents(module_graph, documents, hosts, client, republish, false).await;
}

/// Open documents, other than `except`, with an import that does not resolve.
fn documents_with_unresolved_imports(
    documents: &DashMap<Uri, DocumentState>,
    module_graph: &workspace::ModuleGraph,
    except: &[Uri],
) -> Vec<Uri> {
    documents
        .iter()
        .map(|entry| entry.key().clone())
        .filter(|uri| !except.contains(uri) && module_graph.has_unresolved_paths(uri))
        .collect()
}

/// Re-publish the diagnostics of the open documents among `targets`. With
/// `reindex`, each is indexed again first, so its imports resolve again against
/// the disk.
async fn refresh_documents(
    module_graph: &workspace::ModuleGraph,
    documents: &DashMap<Uri, DocumentState>,
    hosts: &HostIndex,
    client: &Client,
    mut targets: Vec<Uri>,
    reindex: bool,
) {
    targets.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    targets.dedup();
    let mut published = false;
    let mut outbox = Outbox::new(client, hosts);
    for uri in targets {
        let host_functions = host::host_functions(hosts, &uri);
        // Computed with the document guard released before publishing.
        let Some((all_diags, version)) = documents.get(&uri).map(|doc| {
            if reindex {
                module_graph.index_file(
                    &uri,
                    doc.syntax,
                    doc.green.clone(),
                    doc.symbols.clone(),
                    doc.line_index.clone(),
                    doc.text.clone(),
                );
            }
            (
                document_diagnostics(&uri, &doc, module_graph, host_functions),
                doc.version,
            )
        }) else {
            continue;
        };
        outbox.publish(uri, all_diags, version).await;
        published = true;
    }
    outbox.flush().await;
    if published {
        let c = client.clone();
        tokio::spawn(async move {
            let _ = c.semantic_tokens_refresh().await;
        });
    }
}

/// Parse errors and semantic diagnostics of an open document.
fn document_diagnostics(
    uri: &Uri,
    doc: &DocumentState,
    module_graph: &workspace::ModuleGraph,
    host_functions: &[&str],
) -> Vec<Diagnostic> {
    let mut all_diags = errors_to_diagnostics(&doc.errors, &doc.line_index, &doc.text);
    let semantic = diagnostics::check_file(
        uri,
        doc.syntax,
        &doc.symbols,
        module_graph,
        &doc.green,
        !doc.errors.is_empty(),
        host_functions,
    );
    all_diags.extend(semantic_to_lsp(semantic, &doc.line_index, &doc.text));
    all_diags
}

// ── Check Workspace ─────────────────────────────────────────────────

struct ParsedFile {
    uri: Uri,
    syntax: Syntax,
    green: GreenNode,
    errors: Vec<(String, TextRange)>,
    line_index: LineIndex,
    text: String,
    symbols: Arc<symbols::FileSymbols>,
}

/// A host that is not open, with the blocks its text on disk holds.
struct ParsedHost {
    uri: Uri,
    dialect: &'static HostDialect,
    blocks: Vec<DiskBlock>,
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
async fn check_workspace(
    root: &Path,
    client: &Client,
    documents: &DashMap<Uri, DocumentState>,
    hosts: &HostIndex,
    module_graph: &workspace::ModuleGraph,
    runtime_config: &RuntimeConfig,
) {
    let files = collect_sass_files(root, runtime_config);
    if files.is_empty() {
        () = client
            .show_message(
                tower_lsp_server::ls_types::MessageType::INFO,
                "sass-analyzer: no SCSS/Sass files found in workspace",
            )
            .await;
        return;
    }

    let total = files.len();
    let token = tower_lsp_server::ls_types::ProgressToken::String(
        "sass-analyzer/checkWorkspace".to_owned(),
    );
    let _ = client.create_work_done_progress(token.clone()).await;
    let progress = client
        .progress(token, "Checking workspace")
        .with_percentage(0)
        .with_message(format!("0/{total} files"))
        .begin()
        .await;

    let max_size = runtime_config.max_file_size();
    let mut total_diags = 0u64;
    let mut files_with_diags = 0u64;

    let mut parsed_files: Vec<ParsedFile> = Vec::with_capacity(files.len());
    let mut parsed_hosts: Vec<ParsedHost> = Vec::new();

    // Phase 1: parse all files, index into module graph
    for (i, path) in files.iter().enumerate() {
        let uri = path_to_uri(path);

        // Files already open in the editor are skipped: their in-memory version
        // is used.
        if let Some(dialect) = embedded::dialect_for_path(path) {
            if let Some(blocks) =
                index_disk_host(hosts, module_graph, runtime_config, &uri, path, dialect)
            {
                parsed_hosts.push(ParsedHost {
                    uri,
                    dialect,
                    blocks,
                });
            }
        } else if !documents.contains_key(&uri)
            && let Ok(text) = std::fs::read_to_string(path)
            && text.len() <= max_size
        {
            let syntax = Syntax::from_path(path);
            let Some((green, errors)) = parse_document(&text, syntax) else {
                continue;
            };
            let line_index = LineIndex::new(&text);
            let file_symbols = {
                let tree_root = SyntaxNode::new_root(green.clone());
                Arc::new(symbols::collect_symbols(&tree_root))
            };
            module_graph.index_file(
                &uri,
                syntax,
                green.clone(),
                file_symbols.clone(),
                line_index.clone(),
                text.clone(),
            );
            parsed_files.push(ParsedFile {
                uri,
                syntax,
                green,
                errors,
                line_index,
                text,
                symbols: file_symbols,
            });
        }

        if (i + 1) % 100 == 0 {
            let pct = ((i + 1) as f64 / total as f64 * 50.0) as u32;
            progress
                .report_with_message(format!("Indexing {}/{total}", i + 1), pct)
                .await;
            tokio::task::yield_now().await;
        }
    }

    // Phase 2: run diagnostics on all parsed disk files
    let disk_total = parsed_files.len() + parsed_hosts.len();
    for (i, pf) in parsed_files.iter().enumerate() {
        let mut all_diagnostics = errors_to_diagnostics(&pf.errors, &pf.line_index, &pf.text);
        let semantic = diagnostics::check_file(
            &pf.uri,
            pf.syntax,
            &pf.symbols,
            module_graph,
            &pf.green,
            !pf.errors.is_empty(),
            &[],
        );
        all_diagnostics.extend(semantic_to_lsp(semantic, &pf.line_index, &pf.text));

        if !all_diagnostics.is_empty() {
            total_diags += all_diagnostics.len() as u64;
            files_with_diags += 1;
        }
        publish(client, pf.uri.clone(), all_diagnostics, None).await;

        if (i + 1) % 50 == 0 {
            let pct = (50.0 + (i + 1) as f64 / disk_total.max(1) as f64 * 40.0) as u32;
            progress
                .report_with_message(format!("Checking {}/{disk_total}", i + 1), pct)
                .await;
            tokio::task::yield_now().await;
        }
    }

    // The hosts that are not open, each published once for all its blocks.
    for (i, parsed) in parsed_hosts.into_iter().enumerate() {
        let ParsedHost {
            uri,
            dialect,
            blocks,
        } = parsed;
        // Opened since it was indexed: the worker publishes the editor's text.
        if is_open_host(hosts, &uri) {
            continue;
        }
        let all_diagnostics = disk_host_diagnostics(&uri, dialect, blocks, module_graph);
        if !all_diagnostics.is_empty() {
            total_diags += all_diagnostics.len() as u64;
            files_with_diags += 1;
        }
        publish(client, uri, all_diagnostics, None).await;

        let checked = parsed_files.len() + i + 1;
        if checked.is_multiple_of(50) {
            let pct = (50.0 + checked as f64 / disk_total.max(1) as f64 * 40.0) as u32;
            progress
                .report_with_message(format!("Checking {checked}/{disk_total}"), pct)
                .await;
            tokio::task::yield_now().await;
        }
    }

    // Phase 3: re-check open files (they may now resolve more imports)
    // Collected first: a shard guard held across the publish below would block a
    // handler writing to that shard, which can keep the client channel from draining.
    let open_uris: Vec<Uri> = documents.iter().map(|entry| entry.key().clone()).collect();
    let mut outbox = Outbox::new(client, hosts);
    for uri in open_uris {
        let host_functions = host::host_functions(hosts, &uri);
        let Some((all_diagnostics, version)) = documents.get(&uri).map(|doc| {
            (
                document_diagnostics(&uri, &doc, module_graph, host_functions),
                doc.version,
            )
        }) else {
            continue;
        };
        if !all_diagnostics.is_empty() {
            total_diags += all_diagnostics.len() as u64;
            files_with_diags += 1;
        }
        outbox.publish(uri, all_diagnostics, version).await;
    }
    outbox.flush().await;

    progress
        .finish_with_message(format!(
            "Checked {total} files — {total_diags} diagnostics in {files_with_diags} files"
        ))
        .await;
}

fn path_to_uri(path: &Path) -> Uri {
    workspace::path_to_uri(path)
}

/// The stylesheets under `root`, and the host files whose language is served.
fn collect_sass_files(root: &Path, runtime_config: &RuntimeConfig) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_sass_recursive(root, runtime_config, &mut files);
    files.sort();
    files
}

fn collect_sass_recursive(dir: &Path, runtime_config: &RuntimeConfig, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "node_modules" || name == "dist" || name == "build"
            {
                continue;
            }
            collect_sass_recursive(&path, runtime_config, out);
        } else if path
            .extension()
            .is_some_and(|ext| ext == "scss" || ext == "sass")
            || embedded::dialect_for_path(&path)
                .is_some_and(|dialect| runtime_config.serves_embedded(dialect.language_ids))
        {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── is_sass_file ────────────────────────────────────────────────

    #[test]
    fn is_sass_file_scss_extension() {
        let uri: Uri = "file:///project/styles.scss".parse().unwrap();
        assert!(!is_sass_file(&uri));
    }

    #[test]
    fn is_sass_file_sass_extension() {
        let uri: Uri = "file:///project/styles.sass".parse().unwrap();
        assert!(is_sass_file(&uri));
    }

    #[test]
    fn is_sass_file_css_extension() {
        let uri: Uri = "file:///project/styles.css".parse().unwrap();
        assert!(!is_sass_file(&uri));
    }

    #[test]
    fn is_css_file_in_any_case() {
        for uri in [
            "file:///p/a.css",
            "file:///p/Foo.CSS",
            "file:///p/b.Css?x=1",
        ] {
            let uri: Uri = uri.parse().unwrap();
            assert!(is_css_file(&uri), "{uri:?}");
        }
        let uri: Uri = "file:///p/a.scss".parse().unwrap();
        assert!(!is_css_file(&uri));
    }

    #[test]
    fn is_sass_file_no_extension() {
        let uri: Uri = "file:///project/styles".parse().unwrap();
        assert!(!is_sass_file(&uri));
    }

    #[test]
    fn is_sass_file_with_query_params() {
        let uri: Uri = "file:///project/styles.sass?version=1".parse().unwrap();
        assert!(is_sass_file(&uri));
    }

    #[test]
    fn is_sass_file_partial_underscore() {
        let uri: Uri = "file:///project/_mixins.sass".parse().unwrap();
        assert!(is_sass_file(&uri));
    }

    // ── parse_document ──────────────────────────────────────────────

    #[test]
    fn parse_document_scss_valid() {
        let result = parse_document(".btn { color: red; }", Syntax::Scss);
        assert!(result.is_some());
        let (green, errors) = result.unwrap();
        assert!(errors.is_empty());
        let root = SyntaxNode::new_root(green);
        assert_eq!(root.text().to_string(), ".btn { color: red; }");
    }

    #[test]
    fn parse_document_scss_with_errors() {
        let result = parse_document("{{ invalid", Syntax::Scss);
        assert!(result.is_some());
        let (green, errors) = result.unwrap();
        assert!(
            !errors.is_empty(),
            "malformed SCSS should produce parse errors"
        );
        let root = SyntaxNode::new_root(green);
        assert_eq!(root.text().to_string(), "{{ invalid");
    }

    #[test]
    fn parse_document_sass_syntax() {
        let result = parse_document(".btn\n  color: red\n", Syntax::Sass);
        assert!(result.is_some());
        let (green, errors) = result.unwrap();
        assert!(errors.is_empty(), "errors: {errors:?}");
        let root = SyntaxNode::new_root(green);
        assert_eq!(root.text().to_string(), ".btn\n  color: red\n");
    }

    #[test]
    fn parse_document_empty_input() {
        let result = parse_document("", Syntax::Scss);
        assert!(result.is_some());
        let (_green, errors) = result.unwrap();
        assert!(errors.is_empty());
    }

    // ── errors_to_diagnostics ───────────────────────────────────────

    #[test]
    fn errors_to_diagnostics_empty() {
        let li = sass_parser::line_index::LineIndex::new("");
        let diags = errors_to_diagnostics(&[], &li, "");
        assert!(diags.is_empty());
    }

    #[test]
    fn errors_to_diagnostics_single_error() {
        let src = ".btn { color: ; }";
        let li = sass_parser::line_index::LineIndex::new(src);
        let errors = vec![(
            "expected value".to_owned(),
            TextRange::new(14.into(), 14.into()),
        )];
        let diags = errors_to_diagnostics(&errors, &li, src);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].message, "expected value");
        assert_eq!(diags[0].severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(diags[0].source.as_deref(), Some("sass-analyzer"));
    }

    #[test]
    fn errors_to_diagnostics_multiple_errors() {
        let src = ".btn { }";
        let li = sass_parser::line_index::LineIndex::new(src);
        let errors = vec![
            ("error one".to_owned(), TextRange::new(0.into(), 1.into())),
            ("error two".to_owned(), TextRange::new(5.into(), 6.into())),
        ];
        let diags = errors_to_diagnostics(&errors, &li, src);
        assert_eq!(diags.len(), 2);
        assert_eq!(diags[0].message, "error one");
        assert_eq!(diags[1].message, "error two");
    }

    // ── apply_parse ─────────────────────────────────────────────────

    fn defines(graph: &workspace::ModuleGraph, uri: &Uri, name: &str) -> bool {
        graph
            .get_symbols(uri)
            .is_some_and(|s| s.definitions.iter().any(|d| d.name == name))
    }

    #[test]
    fn stale_parse_changes_no_state() {
        let documents = DashMap::new();
        let graph = workspace::ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let uri: Uri = "file:///a.scss".parse().unwrap();

        let published = apply_parse(&documents, &graph, &uri, 5, "$new: 1;\n".to_owned(), None);
        assert!(published.is_some());

        let published = apply_parse(&documents, &graph, &uri, 3, "$old: 1;\n".to_owned(), None);
        assert!(published.is_none(), "a stale parse must not be published");
        assert_eq!(documents.get(&uri).unwrap().text, "$new: 1;\n");
        assert!(
            defines(&graph, &uri, "new"),
            "the module graph lost the newer version"
        );
        assert!(
            !defines(&graph, &uri, "old"),
            "the module graph indexed a stale parse"
        );
    }

    #[test]
    fn same_version_parse_is_applied() {
        let documents = DashMap::new();
        let graph = workspace::ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let uri: Uri = "file:///a.scss".parse().unwrap();

        apply_parse(&documents, &graph, &uri, 2, "$a: 1;\n".to_owned(), None);
        let published = apply_parse(&documents, &graph, &uri, 2, "$b: 1;\n".to_owned(), None);
        assert!(published.is_some());
        assert_eq!(documents.get(&uri).unwrap().text, "$b: 1;\n");
        assert!(defines(&graph, &uri, "b"));
    }

    // ── external changes ────────────────────────────────────────────

    #[test]
    fn external_change_of_an_open_document_keeps_the_editor_text() {
        let dir = std::env::temp_dir().join(format!("sass_ext_open_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.scss");
        std::fs::write(&path, "$disk: 1;\n").unwrap();
        let uri = workspace::path_to_uri(&path);
        let documents = DashMap::new();
        let config = RuntimeConfig::default();
        let graph = workspace::ModuleGraph::new(Arc::new(RuntimeConfig::default()));

        // The watcher event was checked against the open files before the file
        // was opened, and reaches the worker after the editor's text was indexed.
        apply_parse(
            &documents,
            &graph,
            &uri,
            1,
            "$editor: 1;\n".to_owned(),
            None,
        );
        let changed = apply_external_change(&documents, &graph, &config, &uri, &path);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(!changed);
        assert!(
            defines(&graph, &uri, "editor"),
            "disk text replaced the editor's"
        );
    }

    #[test]
    fn external_change_of_a_closed_file_is_indexed() {
        let dir = std::env::temp_dir().join(format!("sass_ext_closed_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.scss");
        std::fs::write(&path, "$disk: 1;\n").unwrap();
        let uri = workspace::path_to_uri(&path);
        let graph = workspace::ModuleGraph::new(Arc::new(RuntimeConfig::default()));

        let changed = apply_external_change(
            &DashMap::new(),
            &graph,
            &RuntimeConfig::default(),
            &uri,
            &path,
        );
        let _ = std::fs::remove_dir_all(&dir);

        assert!(changed);
        assert!(defines(&graph, &uri, "disk"));
    }

    #[test]
    fn external_delete_of_an_open_document_keeps_it_indexed() {
        let documents = DashMap::new();
        let graph = workspace::ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let uri: Uri = "file:///a.scss".parse().unwrap();
        apply_parse(
            &documents,
            &graph,
            &uri,
            1,
            "$editor: 1;\n".to_owned(),
            None,
        );

        assert!(!apply_external_delete(&documents, &graph, &uri));
        assert!(defines(&graph, &uri, "editor"));
    }

    #[test]
    fn external_delete_of_a_closed_file_drops_it() {
        let graph = workspace::ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let uri: Uri = "file:///a.scss".parse().unwrap();
        apply_parse(
            &DashMap::new(),
            &graph,
            &uri,
            1,
            "$a: 1;\n".to_owned(),
            None,
        );

        assert!(apply_external_delete(&DashMap::new(), &graph, &uri));
        assert!(!defines(&graph, &uri, "a"));
    }

    // ── apply_host_parse ────────────────────────────────────────────

    struct HostFixture {
        documents: DashMap<Uri, DocumentState>,
        hosts: HostIndex,
        graph: workspace::ModuleGraph,
        uri: Uri,
    }

    impl HostFixture {
        fn new(uri: Uri) -> Self {
            Self {
                documents: DashMap::new(),
                hosts: HostIndex::new(),
                graph: workspace::ModuleGraph::new(Arc::new(RuntimeConfig::default())),
                uri,
            }
        }

        fn parse(&self, version: i32, text: &str, check: Check) -> Option<Vec<Diagnostic>> {
            apply_host_parse(
                &self.documents,
                &self.hosts,
                &self.graph,
                &self.uri,
                version,
                text,
                &embedded::dialect::VUE,
                check,
            )
        }

        fn key(&self, ordinal: u32) -> Uri {
            embedded::key::block_key(&self.uri, ordinal)
        }
    }

    fn start_lines(diagnostics: &[Diagnostic]) -> Vec<u32> {
        diagnostics.iter().map(|d| d.range.start.line).collect()
    }

    const BLOCK: &str = "<style lang=\"scss\">\n$a: 1;\n.a { b: $nope; }\n</style>\n";

    #[test]
    fn edit_outside_the_blocks_of_a_host_parses_nothing() {
        let host = HostFixture::new("file:///p/App.vue".parse().unwrap());
        let first = host
            .parse(1, &format!("<template/>\n{BLOCK}"), Check::Unchecked)
            .unwrap();
        assert_eq!(start_lines(&first), [3]);
        let green = host.documents.get(&host.key(0)).unwrap().green.clone();

        let parses = parse_count();
        let second = host
            .parse(
                2,
                &format!("<template>\n  <p>typed</p>\n</template>\n{BLOCK}<script/>\n"),
                Check::Unchecked,
            )
            .unwrap();
        assert_eq!(parse_count(), parses, "an edit of the template parsed Sass");
        assert_eq!(start_lines(&second), [5], "the diagnostics did not move");
        assert_eq!(second[0].message, first[0].message);
        assert_eq!(host.documents.get(&host.key(0)).unwrap().green, green);
        assert_eq!(host.hosts.get(&host.uri).unwrap().version, Some(2));
    }

    #[test]
    fn stale_host_parse_changes_no_state() {
        let host = HostFixture::new("file:///p/App.vue".parse().unwrap());
        host.parse(5, BLOCK, Check::Unchecked).unwrap();
        let stale = host.parse(3, "<style lang=\"scss\">$old: 1;</style>", Check::Unchecked);
        assert!(stale.is_none(), "a stale parse must not be published");
        assert!(defines(&host.graph, &host.key(0), "a"));
        assert!(!defines(&host.graph, &host.key(0), "old"));
        assert_eq!(host.hosts.get(&host.uri).unwrap().version, Some(5));
    }

    #[test]
    fn states_stored_at_once_are_indexed_by_the_next_parse() {
        let host = HostFixture::new("file:///p/App.vue".parse().unwrap());
        let stored = host.parse(1, BLOCK, Check::Later).unwrap();
        assert!(stored.is_empty(), "nothing is checked before it is indexed");
        assert!(host.documents.contains_key(&host.key(0)));
        assert!(!host.graph.contains(&host.key(0)));

        let parses = parse_count();
        let checked = host.parse(1, BLOCK, Check::Unchecked).unwrap();
        assert_eq!(parse_count(), parses, "the stored state was parsed again");
        assert_eq!(start_lines(&checked), [2]);
        assert!(defines(&host.graph, &host.key(0), "a"));
    }

    #[test]
    fn removed_block_leaves_the_documents_and_the_graph() {
        let host = HostFixture::new("file:///p/App.vue".parse().unwrap());
        host.parse(1, &format!("{BLOCK}{BLOCK}"), Check::Unchecked)
            .unwrap();
        assert!(host.graph.contains(&host.key(1)));

        let left = host.parse(2, BLOCK, Check::Unchecked).unwrap();
        assert_eq!(start_lines(&left), [2]);
        assert!(!host.documents.contains_key(&host.key(1)));
        assert!(!host.graph.contains(&host.key(1)));
        assert!(host.graph.contains(&host.key(0)));
    }

    #[test]
    fn closed_host_leaves_nothing_behind() {
        let host = HostFixture::new("file:///p/App.vue".parse().unwrap());
        host.parse(1, &format!("{BLOCK}{BLOCK}"), Check::Unchecked)
            .unwrap();

        assert!(close_host(
            &host.documents,
            &host.hosts,
            &host.graph,
            &host.uri
        ));
        assert!(host.documents.is_empty());
        assert!(host.hosts.is_empty());
        assert!(!host.graph.contains(&host.key(0)));
        assert!(!host.graph.contains(&host.key(1)));
        assert!(!close_host(
            &host.documents,
            &host.hosts,
            &host.graph,
            &host.uri
        ));
    }

    #[test]
    fn unchanged_block_is_checked_again_only_when_asked() {
        let dir = std::env::temp_dir().join(format!("sass_host_recheck_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let host = HostFixture::new(workspace::path_to_uri(&dir.join("App.vue")));
        let text = "<style lang=\"scss\">\n@use \"late\";\n</style>\n";

        let missing = host.parse(1, text, Check::Unchecked).unwrap();
        std::fs::write(dir.join("_late.scss"), "$c: red;\n").unwrap();
        let parses = parse_count();
        let kept = host.parse(1, text, Check::Unchecked).unwrap();
        let rechecked = host.parse(1, text, Check::All).unwrap();
        let block_parses = parse_count() - parses;
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(start_lines(&missing), [1]);
        assert_eq!(start_lines(&kept), [1], "an unchanged block was checked");
        assert!(rechecked.is_empty(), "{rechecked:?}");
        assert_eq!(block_parses, 0, "checking a block again parsed it");
    }

    // ── hosts on disk ───────────────────────────────────────────────

    struct DiskHost {
        dir: PathBuf,
        path: PathBuf,
        host: HostFixture,
        config: RuntimeConfig,
    }

    impl DiskHost {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("sass_disk_{name}_{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("App.vue");
            Self {
                host: HostFixture::new(workspace::path_to_uri(&path)),
                dir,
                path,
                config: RuntimeConfig::default(),
            }
        }

        fn index(&self, text: &str) -> Option<Vec<DiskBlock>> {
            std::fs::write(&self.path, text).unwrap();
            index_disk_host(
                &self.host.hosts,
                &self.host.graph,
                &self.config,
                &self.host.uri,
                &self.path,
                &embedded::dialect::VUE,
            )
        }
    }

    impl Drop for DiskHost {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn host_on_disk_is_indexed_into_the_graph_alone() {
        let disk = DiskHost::new("index");
        let blocks = disk.index(&format!("<template/>\n{BLOCK}")).unwrap();
        let host = &disk.host;

        assert_eq!(blocks.len(), 1);
        assert!(defines(&host.graph, &host.key(0), "a"));
        assert!(host.documents.is_empty(), "a host on disk is not open");
        let entry = host.hosts.get(&host.uri).unwrap().clone();
        assert_eq!(entry.version, None);
        assert_eq!(entry.blocks[0].origin.line, 2);

        let diagnostics =
            disk_host_diagnostics(&host.uri, &embedded::dialect::VUE, blocks, &host.graph);
        assert_eq!(start_lines(&diagnostics), [3]);
    }

    #[test]
    fn host_on_disk_follows_its_text() {
        let disk = DiskHost::new("follow");
        disk.index(&format!("{BLOCK}{BLOCK}")).unwrap();
        let host = &disk.host;
        assert!(host.graph.contains(&host.key(1)));

        let left = disk.index("<style lang=\"scss\">$b: 1;</style>\n").unwrap();
        assert_eq!(left.len(), 1);
        assert!(defines(&host.graph, &host.key(0), "b"));
        assert!(!defines(&host.graph, &host.key(0), "a"));
        assert!(!host.graph.contains(&host.key(1)));

        let none = disk.index("<style>.css {}</style>\n").unwrap();
        assert!(none.is_empty());
        assert!(!host.graph.contains(&host.key(0)));
        assert!(host.hosts.is_empty(), "a host with no Sass keeps no entry");
        assert!(disk.index("<template/>\n").is_none());
    }

    #[test]
    fn open_host_is_not_indexed_from_disk() {
        let disk = DiskHost::new("open");
        let host = &disk.host;
        host.parse(
            1,
            "<style lang=\"scss\">$editor: 1;</style>",
            Check::Unchecked,
        )
        .unwrap();

        assert!(
            disk.index("<style lang=\"scss\">$disk: 1;</style>")
                .is_none()
        );
        assert!(defines(&host.graph, &host.key(0), "editor"));
        assert_eq!(host.hosts.get(&host.uri).unwrap().version, Some(1));

        remove_disk_host(&host.hosts, &host.graph, &host.uri);
        assert!(defines(&host.graph, &host.key(0), "editor"));
    }

    #[test]
    fn opening_a_host_indexed_from_disk_replaces_its_blocks() {
        let disk = DiskHost::new("reopen");
        disk.index(&format!("{BLOCK}{BLOCK}")).unwrap();
        let host = &disk.host;

        let opened = host
            .parse(
                1,
                "<style lang=\"scss\">$editor: 1;</style>",
                Check::Unchecked,
            )
            .unwrap();
        assert!(opened.is_empty(), "{opened:?}");
        assert!(defines(&host.graph, &host.key(0), "editor"));
        assert!(!host.graph.contains(&host.key(1)));
        assert_eq!(host.hosts.get(&host.uri).unwrap().version, Some(1));
    }

    #[test]
    fn host_on_disk_of_a_language_not_served_is_left_alone() {
        let disk = DiskHost::new("unserved");
        disk.config.apply(
            &serde_json::from_str(r#"{ "embedded": { "languages": ["svelte"] } }"#).unwrap(),
        );
        assert!(disk.index(BLOCK).is_none());
        assert!(disk.host.hosts.is_empty());
        assert!(!disk.host.graph.contains(&disk.host.key(0)));
    }

    #[test]
    fn host_on_disk_over_the_size_limit_is_left_alone() {
        let disk = DiskHost::new("large");
        disk.config
            .apply(&serde_json::from_str(r#"{ "maxFileSize": 1024 }"#).unwrap());
        let padding = format!("<!-- {} -->\n", "x".repeat(1024));
        assert!(disk.index(&format!("{padding}{BLOCK}")).is_none());
        assert!(disk.host.hosts.is_empty());
    }

    #[test]
    fn removed_host_on_disk_leaves_nothing_behind() {
        let disk = DiskHost::new("remove");
        disk.index(&format!("{BLOCK}{BLOCK}")).unwrap();
        let host = &disk.host;

        remove_disk_host(&host.hosts, &host.graph, &host.uri);
        assert!(host.hosts.is_empty());
        assert!(!host.graph.contains(&host.key(0)));
        assert!(!host.graph.contains(&host.key(1)));
    }

    #[test]
    fn workspace_files_include_the_hosts_that_are_served() {
        let dir = std::env::temp_dir().join(format!("sass_collect_{}", std::process::id()));
        for sub in ["src", "node_modules", ".cache"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        for file in [
            "a.scss",
            "src/App.vue",
            "src/Page.astro",
            "src/Card.svelte",
            "src/main.ts",
            "node_modules/Dep.vue",
            ".cache/Old.vue",
        ] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let names = |config: &RuntimeConfig| -> Vec<String> {
            collect_sass_files(&dir, config)
                .iter()
                .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        let config = RuntimeConfig::default();
        let all = names(&config);
        config.apply(&serde_json::from_str(r#"{ "embedded": { "languages": ["vue"] } }"#).unwrap());
        let vue = names(&config);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(all, ["a.scss", "App.vue", "Card.svelte", "Page.astro"]);
        assert_eq!(vue, ["a.scss", "App.vue"]);
    }

    // ── try_incremental_or_full ─────────────────────────────────────

    #[test]
    fn try_incremental_or_full_no_incremental() {
        let result = try_incremental_or_full(None, ".btn { color: red; }", Syntax::Scss);
        assert!(result.is_some());
    }

    #[test]
    fn try_incremental_or_full_sass_file_always_full() {
        let result = try_incremental_or_full(None, ".btn\n  color: red\n", Syntax::Sass);
        assert!(result.is_some());
    }
}

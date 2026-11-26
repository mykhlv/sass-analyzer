mod ast_helpers;
mod builtins;
mod call_hierarchy;
mod code_actions;
mod completion;
mod config;
mod convert;
mod css_properties;
mod css_values;
mod diagnostics;
mod embedded;
mod folding;
mod highlights;
mod hover;
mod inlay_hints;
mod navigation;
mod sassdoc;
mod selection;
mod semantic_tokens;
mod signature_help;
mod symbols;
mod syntax;
mod worker;
mod workspace;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use dashmap::DashMap;
use sass_parser::syntax::{GreenNode, SyntaxNode};
use sass_parser::text_range::{TextRange, TextSize};
use tokio::sync::mpsc;
use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::{
    CallHierarchyIncomingCall, CallHierarchyIncomingCallsParams, CallHierarchyItem,
    CallHierarchyOutgoingCall, CallHierarchyOutgoingCallsParams, CallHierarchyPrepareParams,
    CallHierarchyServerCapability, CodeActionKind, CodeActionOptions, CodeActionOrCommand,
    CodeActionParams, CodeActionProviderCapability, CompletionOptions, CompletionParams,
    CompletionResponse, DidChangeConfigurationParams, DidChangeTextDocumentParams,
    DidChangeWatchedFilesParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DidSaveTextDocumentParams, DocumentHighlight, DocumentHighlightParams, DocumentLink,
    DocumentLinkOptions, DocumentLinkParams, DocumentSymbolParams, DocumentSymbolResponse,
    ExecuteCommandOptions, ExecuteCommandParams, FileChangeType, FileSystemWatcher, FoldingRange,
    FoldingRangeParams, FoldingRangeProviderCapability, GlobPattern, GotoDefinitionParams,
    GotoDefinitionResponse, Hover, HoverParams, InitializeParams, InitializeResult,
    InitializedParams, InlayHint, InlayHintParams, Location, OneOf, PrepareRenameResponse,
    ReferenceParams, Registration, RenameOptions, RenameParams, SelectionRange,
    SelectionRangeParams, SelectionRangeProviderCapability, SemanticTokenModifier,
    SemanticTokenType, SemanticTokens, SemanticTokensFullOptions, SemanticTokensLegend,
    SemanticTokensOptions, SemanticTokensParams, SemanticTokensResult,
    SemanticTokensServerCapabilities, ServerCapabilities, ServerInfo, SignatureHelp,
    SignatureHelpOptions, SignatureHelpParams, SymbolInformation, TextDocumentPositionParams,
    TextDocumentSyncCapability, TextDocumentSyncKind, Uri, WorkDoneProgressOptions, WorkspaceEdit,
    WorkspaceSymbolParams, WorkspaceSymbolResponse,
};
use tower_lsp_server::{Client, LanguageServer, LspService, Server};

pub(crate) enum Task {
    Parse {
        uri: Uri,
        version: i32,
        text: String,
        incremental: Option<IncrementalEdit>,
        /// The dialect of a host document, whose text is not a stylesheet but
        /// holds some in its style blocks.
        host: Option<&'static embedded::HostDialect>,
        /// Index and check the document again even where its text did not
        /// change, as after a change of the settings that imports resolve by.
        recheck: bool,
    },
    Close {
        uri: Uri,
    },
    /// The file-watcher events of one `didChangeWatchedFiles` notification, handled
    /// together so that the documents they affect are re-checked once.
    External {
        events: Vec<ExternalEvent>,
    },
    CheckWorkspace {
        root: PathBuf,
    },
}

pub(crate) enum ExternalEvent {
    /// A stylesheet or a host file created or changed on disk.
    Changed {
        uri: Uri,
        path: PathBuf,
    },
    /// A CSS file created on disk. An import may load it, but it is not a Sass
    /// module of its own: it is indexed only once an import resolves to it.
    CssCreated {
        uri: Uri,
    },
    Deleted {
        uri: Uri,
    },
}

pub(crate) struct IncrementalEdit {
    pub(crate) old_green: GreenNode,
    pub(crate) old_errors: Vec<(String, TextRange)>,
    pub(crate) edit: sass_parser::reparse::TextEdit,
}

/// LSP backend state.
///
/// # Eventual consistency model
///
/// Two maps hold per-file state at different stages of the pipeline:
///
/// - **`source_texts`** — the latest version and text of each open URI, and the
///   dialect of one that is a host of style blocks. Updated
///   synchronously in `did_open`/`did_change`/`did_close`. Used by
///   `did_change_watched_files` to skip external changes for open files.
///
/// - **`documents`** — updated *asynchronously* by the debounced worker after parsing.
///   May lag behind `source_texts` by up to `debounce_ms`.
///
/// Read-only handlers (hover, completions, goto-def) read from `documents` and thus
/// operate on a slightly stale but internally consistent snapshot.
struct Backend {
    client: Client,
    /// Parsed state per file, updated asynchronously by the worker after debounce.
    documents: Arc<DashMap<Uri, DocumentState>>,
    /// Latest version and text of each open file, updated synchronously in
    /// `did_open`/`did_change`/`did_close`. Used by `did_change_watched_files` to skip
    /// external changes for open files, and to re-parse open files on a settings change.
    source_texts: Arc<DashMap<Uri, OpenText>>,
    /// The style blocks of each host document: one open in the editor, whose
    /// blocks have their parsed state in `documents` under their keys, or one
    /// indexed from disk, whose blocks are in the module graph alone.
    hosts: Arc<embedded::HostIndex>,
    module_graph: Arc<workspace::ModuleGraph>,
    runtime_config: Arc<config::RuntimeConfig>,
    task_tx: mpsc::UnboundedSender<Task>,
    /// Workspace root, captured from `initialize`. Read by `execute_command` to scope
    /// the `sass-analyzer.checkWorkspace` command.
    workspace_root: RwLock<Option<PathBuf>>,
    /// Every workspace folder, primary first. Captured from `initialize`.
    workspace_folders: RwLock<Vec<PathBuf>>,
}

/// What the editor last sent of an open document.
struct OpenText {
    version: i32,
    text: String,
    /// Decided when the document is opened, by its extension or its language.
    host: Option<&'static embedded::HostDialect>,
}

pub(crate) struct DocumentState {
    pub(crate) version: i32,
    pub(crate) syntax: syntax::Syntax,
    pub(crate) text: String,
    pub(crate) green: GreenNode,
    pub(crate) errors: Vec<(String, TextRange)>,
    pub(crate) line_index: sass_parser::line_index::LineIndex,
    pub(crate) symbols: Arc<symbols::FileSymbols>,
}

use embedded::boundary::{self, sealed};
use navigation::to_lsp_document_symbol;
use semantic_tokens::{collect_semantic_tokens, delta_encode};
use worker::run_worker;

/// Compute an incremental edit by diffing old and new full texts.
///
/// Finds the single changed region by scanning from both ends and constructs
/// an `IncrementalEdit` suitable for `incremental_reparse`.
#[allow(clippy::cast_possible_truncation, dead_code)]
pub(crate) fn compute_diff_edit(
    old_green: &GreenNode,
    old_errors: &[(String, TextRange)],
    old_text: &str,
    new_text: &str,
) -> Option<IncrementalEdit> {
    let old_bytes = old_text.as_bytes();
    let new_bytes = new_text.as_bytes();

    // Common prefix length.
    let prefix = old_bytes
        .iter()
        .zip(new_bytes.iter())
        .take_while(|(a, b)| a == b)
        .count();

    // Common suffix length (not overlapping with prefix).
    let suffix = old_bytes[prefix..]
        .iter()
        .rev()
        .zip(new_bytes[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();

    let delete = old_bytes.len() - prefix - suffix;
    let insert = new_bytes.len() - prefix - suffix;

    // Identical texts — no edit needed.
    if delete == 0 && insert == 0 {
        return None;
    }

    Some(IncrementalEdit {
        old_green: old_green.clone(),
        old_errors: old_errors.to_vec(),
        edit: sass_parser::reparse::TextEdit {
            offset: TextSize::from(u32::try_from(prefix).ok()?),
            delete: TextSize::from(u32::try_from(delete).ok()?),
            insert_len: TextSize::from(u32::try_from(insert).ok()?),
        },
    })
}

/// Build the set of filesystem roots the server is allowed to read from.
///
/// Every workspace folder is allowed. `load_paths` and `import_aliases` are relative to
/// the primary folder, matching how `config::build_resolver` resolves them.
pub(crate) fn compute_allowed_roots(
    folders: &[PathBuf],
    config: &config::SassAnalyzerConfig,
) -> Vec<PathBuf> {
    let Some(primary) = folders.first() else {
        return Vec::new();
    };
    let mut roots: Vec<PathBuf> = folders.to_vec();
    for lp in &config.load_paths {
        roots.push(primary.join(lp));
    }
    for target in config.import_aliases.values() {
        for p in target.paths() {
            roots.push(primary.join(p));
        }
    }
    roots
}

impl Backend {
    /// Take in a text of an open document: store what parses at once, and leave
    /// the rest to the worker. `recheck` is for a text that did not change.
    fn ingest(&self, uri: Uri, open: &OpenText, eager: bool, recheck: bool) {
        let OpenText {
            version,
            ref text,
            host,
        } = *open;
        if let Some(dialect) = host {
            if !self.runtime_config.serves_embedded(dialect.language_ids) {
                // Not a stylesheet either: whatever was served of it goes.
                if self.hosts.contains_key(&uri) {
                    self.send(Task::Close { uri });
                }
                return;
            }
            if eager {
                worker::apply_host_parse(
                    &self.documents,
                    &self.hosts,
                    &self.module_graph,
                    &uri,
                    version,
                    text,
                    dialect,
                    worker::Check::Later,
                );
            }
        } else if eager {
            // Eagerly parse and insert into `documents` so that goto-definition,
            // hover, etc. work immediately — before the debounced worker fires.
            // Deliberately skips `module_graph.index_file`: cross-file resolution
            // is deferred to the worker, which overwrites this entry with full
            // indexing + diagnostics after debounce.
            let syntax = syntax::Syntax::from_uri(&uri);
            if let Some((green, errors)) = worker::parse_document(text, syntax) {
                let line_index = sass_parser::line_index::LineIndex::new(text);
                let file_symbols = {
                    let root = SyntaxNode::new_root(green.clone());
                    Arc::new(symbols::collect_symbols(&root))
                };
                self.documents.insert(
                    uri.clone(),
                    DocumentState {
                        version,
                        syntax,
                        text: text.clone(),
                        green,
                        errors,
                        line_index,
                        symbols: file_symbols,
                    },
                );
            }
        }
        self.send(Task::Parse {
            uri,
            version,
            text: text.clone(),
            incremental: None,
            host,
            recheck,
        });
    }

    fn send(&self, task: Task) {
        if self.task_tx.send(task).is_err() {
            tracing::error!("worker channel closed, task dropped");
        }
    }
}

// ── LanguageServer impl ─────────────────────────────────────────────

impl LanguageServer for Backend {
    #[allow(deprecated)] // root_uri is deprecated but still widely sent by editors
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        // Extract workspace root from workspace_folders or root_uri.
        let workspace_root = params
            .workspace_folders
            .as_ref()
            .and_then(|folders| folders.first())
            .and_then(|f| f.uri.to_file_path().map(std::borrow::Cow::into_owned))
            .or_else(|| {
                params
                    .root_uri
                    .as_ref()
                    .and_then(|u| u.to_file_path().map(std::borrow::Cow::into_owned))
            });

        let lsp_config: config::SassAnalyzerConfig = params
            .initialization_options
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        self.runtime_config.apply(&lsp_config);

        let resolver = config::build_resolver(&lsp_config, workspace_root.as_deref());
        self.module_graph.set_resolver(resolver);
        self.module_graph
            .set_prepend_imports(lsp_config.prepend_imports.clone());

        // Build allowed roots for path traversal protection.
        // Include all workspace folders so multi-root workspaces can resolve
        // cross-folder imports.
        let workspace_folders: Vec<PathBuf> = params
            .workspace_folders
            .as_ref()
            .map(|folders| {
                folders
                    .iter()
                    .filter_map(|f| f.uri.to_file_path().map(std::borrow::Cow::into_owned))
                    .collect()
            })
            .filter(|v: &Vec<PathBuf>| !v.is_empty())
            .or_else(|| workspace_root.clone().map(|r| vec![r]))
            .unwrap_or_default();

        self.module_graph
            .set_allowed_roots(compute_allowed_roots(&workspace_folders, &lsp_config));

        // Store workspace root and folders for didChangeConfiguration.
        {
            let mut guard = self
                .workspace_root
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (*guard).clone_from(&workspace_root);
        }
        {
            let mut guard = self
                .workspace_folders
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (*guard).clone_from(&workspace_folders);
        }

        tracing::info!(?workspace_root, "configured resolver");

        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::FULL,
                )),
                semantic_tokens_provider: Some(
                    SemanticTokensServerCapabilities::SemanticTokensOptions(
                        SemanticTokensOptions {
                            legend: SemanticTokensLegend {
                                token_types: vec![
                                    SemanticTokenType::VARIABLE,
                                    SemanticTokenType::FUNCTION,
                                    SemanticTokenType::new("mixin"),
                                    SemanticTokenType::PARAMETER,
                                    SemanticTokenType::PROPERTY,
                                    SemanticTokenType::TYPE,
                                ],
                                token_modifiers: vec![
                                    SemanticTokenModifier::DECLARATION,
                                    SemanticTokenModifier::DEFINITION,
                                ],
                            },
                            full: Some(SemanticTokensFullOptions::Bool(true)),
                            range: Some(false),
                            ..SemanticTokensOptions::default()
                        },
                    ),
                ),
                document_symbol_provider: Some(OneOf::Left(true)),
                definition_provider: Some(OneOf::Left(true)),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![
                        "$".into(),
                        ".".into(),
                        "@".into(),
                        "\"".into(),
                        "'".into(),
                        "/".into(),
                        ":".into(),
                    ]),
                    ..CompletionOptions::default()
                }),
                hover_provider: Some(tower_lsp_server::ls_types::HoverProviderCapability::Simple(
                    true,
                )),
                references_provider: Some(OneOf::Left(true)),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                })),
                signature_help_provider: Some(SignatureHelpOptions {
                    trigger_characters: Some(vec!["(".into(), ",".into()]),
                    retrigger_characters: Some(vec![")".into()]),
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                }),
                document_link_provider: Some(DocumentLinkOptions {
                    resolve_provider: Some(false),
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                }),
                workspace_symbol_provider: Some(OneOf::Left(true)),
                folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
                document_highlight_provider: Some(OneOf::Left(true)),
                selection_range_provider: Some(SelectionRangeProviderCapability::Simple(true)),
                inlay_hint_provider: Some(OneOf::Left(true)),
                call_hierarchy_provider: Some(CallHierarchyServerCapability::Simple(true)),
                code_action_provider: Some(CodeActionProviderCapability::Options(
                    CodeActionOptions {
                        code_action_kinds: Some(vec![
                            CodeActionKind::QUICKFIX,
                            CodeActionKind::REFACTOR_EXTRACT,
                        ]),
                        ..CodeActionOptions::default()
                    },
                )),
                execute_command_provider: Some(ExecuteCommandOptions {
                    commands: vec!["sass-analyzer.checkWorkspace".to_owned()],
                    ..ExecuteCommandOptions::default()
                }),
                ..ServerCapabilities::default()
            },
            server_info: Some(ServerInfo {
                name: "sass-analyzer".to_owned(),
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            }),
            offset_encoding: None,
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        let files = self.module_graph.file_count();
        let cached = self.module_graph.cached_tree_count();
        tracing::info!(files, cached, "sass-analyzer server initialized");

        // Register file watchers for SCSS/Sass files changed outside the editor, for
        // CSS files, which an import may load, and for the host files, whose style
        // blocks are modules too.
        let watch_options = tower_lsp_server::ls_types::DidChangeWatchedFilesRegistrationOptions {
            watchers: ["scss", "sass", "css", "vue", "svelte", "astro"]
                .into_iter()
                .map(|extension| FileSystemWatcher {
                    glob_pattern: GlobPattern::String(format!("**/*.{extension}")),
                    kind: None, // defaults to Create | Change | Delete
                })
                .collect(),
        };
        let registration = Registration {
            id: "file-watcher".to_owned(),
            method: "workspace/didChangeWatchedFiles".to_owned(),
            register_options: serde_json::to_value(watch_options).ok(),
        };
        if let Err(e) = self.client.register_capability(vec![registration]).await {
            tracing::warn!(?e, "failed to register file watchers");
        }
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let doc = params.text_document;
        if doc.text.len() > self.runtime_config.max_file_size() {
            tracing::warn!(
                uri = ?doc.uri,
                size = doc.text.len(),
                limit = self.runtime_config.max_file_size(),
                "file exceeds size limit, skipping"
            );
            return;
        }
        let open = OpenText {
            version: doc.version,
            text: doc.text,
            host: embedded::dialect_for(&doc.uri, Some(&doc.language_id)),
        };
        self.ingest(doc.uri.clone(), &open, true, false);
        self.source_texts.insert(doc.uri, open);
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;
        let version = params.text_document.version;

        // FULL sync: contentChanges always contains exactly one entry with the
        // complete document text. No incremental application needed — desync
        // is impossible.
        let Some(change) = params.content_changes.into_iter().last() else {
            return;
        };
        let text = change.text;

        if text.len() > self.runtime_config.max_file_size() {
            tracing::warn!(
                ?uri,
                size = text.len(),
                limit = self.runtime_config.max_file_size(),
                "file exceeds size limit, skipping"
            );
            return;
        }

        // A document opened under a language tells nothing by its URI: the
        // dialect is the one it was opened with.
        let host = match self.source_texts.get(&uri) {
            Some(open) => open.host,
            None => embedded::dialect_for(&uri, None),
        };
        let open = OpenText {
            version,
            text,
            host,
        };
        self.ingest(uri.clone(), &open, false, false);
        self.source_texts.insert(uri, open);
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        // VS Code wraps settings under the configurationSection key.
        let value = params
            .settings
            .get("sass-analyzer")
            .cloned()
            .unwrap_or(params.settings);
        let Ok(new_config) = serde_json::from_value::<config::SassAnalyzerConfig>(value) else {
            tracing::warn!("failed to deserialize configuration, ignoring");
            return;
        };
        self.runtime_config.apply(&new_config);

        // Rebuild resolver, prepend imports, and allowed roots from new config.
        let workspace_folders = self
            .workspace_folders
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let workspace_root = workspace_folders.first().cloned();

        let resolver = config::build_resolver(&new_config, workspace_root.as_deref());
        self.module_graph.set_resolver(resolver);
        self.module_graph
            .set_prepend_imports(new_config.prepend_imports.clone());
        self.module_graph
            .set_allowed_roots(compute_allowed_roots(&workspace_folders, &new_config));

        // Re-parse open files so their imports re-resolve with the new resolver.
        // The text goes with its own version: `documents` may still hold an older
        // one, whose version would label this text's diagnostics wrongly.
        for entry in self.source_texts.iter() {
            self.ingest(entry.key().clone(), entry.value(), false, true);
        }

        // A host indexed from disk whose language is no longer served goes, as an
        // open one does.
        let events: Vec<ExternalEvent> = self
            .hosts
            .iter()
            .filter(|entry| {
                entry.version.is_none()
                    && !self
                        .runtime_config
                        .serves_embedded(entry.dialect.language_ids)
            })
            .map(|entry| ExternalEvent::Deleted {
                uri: entry.key().clone(),
            })
            .collect();
        if !events.is_empty() {
            self.send(Task::External { events });
        }

        tracing::info!("configuration updated");
    }

    async fn did_save(&self, _params: DidSaveTextDocumentParams) {}

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        let events: Vec<ExternalEvent> = params
            .changes
            .into_iter()
            // Skip files that are open in the editor — those are tracked
            // by did_open/did_change and have fresher content.
            .filter(|event| !self.source_texts.contains_key(&event.uri))
            .filter_map(|event| {
                if event.typ == FileChangeType::DELETED {
                    return Some(ExternalEvent::Deleted { uri: event.uri });
                }
                // A change to a CSS file changes no Sass member.
                if worker::is_css_file(&event.uri) {
                    return (event.typ == FileChangeType::CREATED)
                        .then_some(ExternalEvent::CssCreated { uri: event.uri });
                }
                // Created or Changed — the worker reads the file.
                let path = event.uri.to_file_path()?.into_owned();
                Some(ExternalEvent::Changed {
                    uri: event.uri,
                    path,
                })
            })
            .collect();
        if !events.is_empty() && self.task_tx.send(Task::External { events }).is_err() {
            tracing::error!("worker channel closed, file-watcher events dropped");
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.source_texts.remove(&params.text_document.uri);
        self.send(Task::Close {
            uri: params.text_document.uri,
        });
    }

    // ── Thin dispatchers ────────────────────────────────────────────

    // A host document's structure is its own language server's: no tokens, no
    // symbols, no folds and no selection ranges come from here for one.

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        let uri = params.text_document.uri;
        if boundary::is_embedded(&self.hosts, &uri) {
            return Ok(None);
        }
        let Some(doc) = self.documents.get(&uri) else {
            return Ok(None);
        };
        let root = SyntaxNode::new_root(doc.green.clone());
        let raw = collect_semantic_tokens(&root);
        let encoded = delta_encode(&raw, &doc.text, &doc.line_index);
        Ok(Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: encoded,
        })))
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let uri = params.text_document.uri;
        if boundary::is_embedded(&self.hosts, &uri) {
            return Ok(None);
        }
        let Some(doc) = self.documents.get(&uri) else {
            return Ok(None);
        };
        let lsp_symbols = doc
            .symbols
            .definitions
            .iter()
            .map(|sym| to_lsp_document_symbol(sym, &doc.line_index, &doc.text))
            .collect();
        Ok(Some(DocumentSymbolResponse::Nested(lsp_symbols)))
    }

    async fn folding_range(&self, params: FoldingRangeParams) -> Result<Option<Vec<FoldingRange>>> {
        if boundary::is_embedded(&self.hosts, &params.text_document.uri) {
            return Ok(Some(Vec::new()));
        }
        Ok(Some(folding::handle_folding_range(&self.documents, params)))
    }

    async fn selection_range(
        &self,
        params: SelectionRangeParams,
    ) -> Result<Option<Vec<SelectionRange>>> {
        if boundary::is_embedded(&self.hosts, &params.text_document.uri) {
            return Ok(None);
        }
        Ok(selection::handle_selection_range(&self.documents, params))
    }

    // Every other request enters through `boundary`, which points one on a host
    // at the block under its position, and every answer leaves through it.

    async fn goto_definition(
        &self,
        mut params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let Ok(route) = boundary::enter(&self.hosts, &mut params) else {
            return Ok(None);
        };
        let response =
            navigation::handle_goto_definition(&self.documents, &self.module_graph, params)
                .and_then(|r| boundary::goto_definition(&self.hosts, route.as_ref(), r));
        Ok(sealed(response))
    }

    async fn document_link(&self, params: DocumentLinkParams) -> Result<Option<Vec<DocumentLink>>> {
        let Some(routes) = boundary::blocks(&self.hosts, &params.text_document.uri) else {
            let links =
                navigation::handle_document_link(&self.documents, &self.module_graph, params)
                    .map(|links| boundary::document_links(&self.hosts, None, links));
            return Ok(sealed(links));
        };
        let mut links = Vec::new();
        for route in routes {
            let mut params = params.clone();
            params.text_document.uri = route.key.clone();
            if let Some(found) =
                navigation::handle_document_link(&self.documents, &self.module_graph, params)
            {
                links.extend(boundary::document_links(&self.hosts, Some(&route), found));
            }
        }
        links.extend(boundary::src_links(&self.hosts, &params.text_document.uri));
        links.sort_by_key(|link| link.range.start);
        Ok(sealed((!links.is_empty()).then_some(links)))
    }

    async fn completion(&self, mut params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let Ok(route) = boundary::enter(&self.hosts, &mut params) else {
            return Ok(None);
        };
        let css = route.is_none() || self.runtime_config.embedded_css_completions();
        let response = completion::handle(&self.documents, &self.module_graph, params, css).await?;
        Ok(sealed(
            response.map(|r| boundary::completion(route.as_ref(), r)),
        ))
    }

    async fn hover(&self, mut params: HoverParams) -> Result<Option<Hover>> {
        let Ok(route) = boundary::enter(&self.hosts, &mut params) else {
            return Ok(None);
        };
        let response = hover::handle(&self.documents, &self.module_graph, params)
            .map(|h| boundary::hover(route.as_ref(), h));
        Ok(sealed(response))
    }

    async fn references(&self, mut params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        if boundary::enter(&self.hosts, &mut params).is_err() {
            return Ok(None);
        }
        let response = navigation::handle_references(&self.documents, &self.module_graph, params)
            .map(|locations| boundary::locations(&self.hosts, locations));
        Ok(sealed(response))
    }

    async fn prepare_rename(
        &self,
        mut params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let Ok(route) = boundary::enter(&self.hosts, &mut params) else {
            return Ok(None);
        };
        let response =
            navigation::handle_prepare_rename(&self.documents, &self.module_graph, params)
                .map(|r| boundary::prepare_rename(route.as_ref(), r));
        Ok(sealed(response))
    }

    async fn rename(&self, mut params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        if boundary::enter(&self.hosts, &mut params).is_err() {
            return Ok(None);
        }
        let response = navigation::handle_rename(&self.documents, &self.module_graph, params)?
            .map(|edit| boundary::workspace_edit(&self.hosts, edit));
        Ok(sealed(response))
    }

    async fn signature_help(
        &self,
        mut params: SignatureHelpParams,
    ) -> Result<Option<SignatureHelp>> {
        if boundary::enter(&self.hosts, &mut params).is_err() {
            return Ok(None);
        }
        Ok(sealed(signature_help::handle(
            &self.documents,
            &self.module_graph,
            params,
        )))
    }

    async fn document_highlight(
        &self,
        mut params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        let Ok(route) = boundary::enter(&self.hosts, &mut params) else {
            return Ok(None);
        };
        let response = highlights::handle_document_highlight(&self.documents, params)
            .map(|h| boundary::highlights(route.as_ref(), h));
        Ok(sealed(response))
    }

    async fn inlay_hint(&self, params: InlayHintParams) -> Result<Option<Vec<InlayHint>>> {
        let Some(requests) = boundary::enter_inlay_hints(&self.hosts, &params) else {
            let hints = inlay_hints::handle(&self.documents, &self.module_graph, params)
                .map(|hints| boundary::inlay_hints(&self.hosts, None, hints));
            return Ok(sealed(hints));
        };
        let mut hints = Vec::new();
        for (route, params) in requests {
            if let Some(found) = inlay_hints::handle(&self.documents, &self.module_graph, params) {
                hints.extend(boundary::inlay_hints(&self.hosts, Some(&route), found));
            }
        }
        Ok(sealed((!hints.is_empty()).then_some(hints)))
    }

    async fn prepare_call_hierarchy(
        &self,
        mut params: CallHierarchyPrepareParams,
    ) -> Result<Option<Vec<CallHierarchyItem>>> {
        if boundary::enter(&self.hosts, &mut params).is_err() {
            return Ok(None);
        }
        let response = call_hierarchy::handle_prepare(&self.documents, &self.module_graph, params)
            .map(|items| boundary::call_items(&self.hosts, items));
        Ok(sealed(response))
    }

    async fn incoming_calls(
        &self,
        mut params: CallHierarchyIncomingCallsParams,
    ) -> Result<Option<Vec<CallHierarchyIncomingCall>>> {
        if boundary::enter_call_item(&self.hosts, &mut params.item).is_err() {
            return Ok(None);
        }
        let response = call_hierarchy::handle_incoming(&self.module_graph, &params)
            .map(|calls| boundary::incoming_calls(&self.hosts, calls));
        Ok(sealed(response))
    }

    async fn outgoing_calls(
        &self,
        mut params: CallHierarchyOutgoingCallsParams,
    ) -> Result<Option<Vec<CallHierarchyOutgoingCall>>> {
        let Ok(route) = boundary::enter_call_item(&self.hosts, &mut params.item) else {
            return Ok(None);
        };
        let response = call_hierarchy::handle_outgoing(&self.module_graph, &params)
            .map(|calls| boundary::outgoing_calls(&self.hosts, route.as_ref(), calls));
        Ok(sealed(response))
    }

    async fn code_action(
        &self,
        mut params: CodeActionParams,
    ) -> Result<Option<Vec<CodeActionOrCommand>>> {
        let Ok(route) = boundary::enter_code_action(&self.hosts, &mut params) else {
            return Ok(None);
        };
        let response =
            code_actions::handle_code_action(&self.documents, &self.module_graph, params).map(
                |actions| {
                    boundary::code_actions(&self.hosts, route.as_ref(), actions)
                        .into_iter()
                        .map(CodeActionOrCommand::CodeAction)
                        .collect()
                },
            );
        Ok(sealed(response))
    }

    async fn execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> Result<Option<serde_json::Value>> {
        if params.command == "sass-analyzer.checkWorkspace" {
            let root = self
                .workspace_root
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(root) = root {
                let _ = self.task_tx.send(Task::CheckWorkspace { root });
            }
            return Ok(None);
        }
        Err(tower_lsp_server::jsonrpc::Error::method_not_found())
    }

    #[allow(deprecated)]
    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Result<Option<WorkspaceSymbolResponse>> {
        let query = params.query.to_lowercase();
        let all = self.module_graph.all_symbols();

        let mut scored: Vec<(u32, SymbolInformation)> = all
            .into_iter()
            .filter_map(|(uri, sym)| {
                let score = completion::fuzzy_score(&sym.name, &query)?;
                let li = self.module_graph.line_index(&uri)?;
                let src = self.module_graph.source_text(&uri)?;
                let range = convert::text_range_to_lsp(sym.selection_range, &li, &src);
                let kind = match sym.kind {
                    symbols::SymbolKind::Variable => {
                        tower_lsp_server::ls_types::SymbolKind::VARIABLE
                    }
                    symbols::SymbolKind::Function => {
                        tower_lsp_server::ls_types::SymbolKind::FUNCTION
                    }
                    symbols::SymbolKind::Mixin => tower_lsp_server::ls_types::SymbolKind::FUNCTION,
                    symbols::SymbolKind::Placeholder => {
                        tower_lsp_server::ls_types::SymbolKind::CLASS
                    }
                };
                let container_name = uri
                    .to_file_path()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
                Some((
                    score,
                    SymbolInformation {
                        name: sym.name,
                        kind,
                        tags: None,
                        deprecated: None,
                        location: Location { uri, range },
                        container_name,
                    },
                ))
            })
            .collect();

        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        scored.truncate(128);
        let matches =
            boundary::symbols(&self.hosts, scored.into_iter().map(|(_, si)| si).collect());

        if matches.is_empty() {
            Ok(None)
        } else {
            Ok(Some(WorkspaceSymbolResponse::Flat(sealed(matches))))
        }
    }
}

// ── Main ────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(tracing::Level::INFO.into()),
        )
        .init();

    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();

    let (service, socket) = LspService::new(|client| {
        let documents = Arc::new(DashMap::new());
        let hosts = Arc::new(embedded::HostIndex::new());
        let runtime_config = Arc::new(config::RuntimeConfig::default());
        let module_graph = Arc::new(workspace::ModuleGraph::new(Arc::clone(&runtime_config)));
        let (task_tx, task_rx) = mpsc::unbounded_channel();
        tokio::spawn(run_worker(
            task_rx,
            client.clone(),
            Arc::clone(&documents),
            Arc::clone(&hosts),
            Arc::clone(&module_graph),
            Arc::clone(&runtime_config),
        ));
        Backend {
            client,
            documents,
            source_texts: Arc::new(DashMap::new()),
            hosts,
            module_graph,
            runtime_config,
            task_tx,
            workspace_root: RwLock::new(None),
            workspace_folders: RwLock::new(Vec::new()),
        }
    });
    Server::new(stdin, stdout, socket).serve(service).await;
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests;

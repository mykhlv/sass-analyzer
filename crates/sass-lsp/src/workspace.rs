use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use dashmap::DashMap;
use sass_parser::imports::{self, ImportKind, ImportRef};
use sass_parser::resolver::{ModuleResolver, ResolveError, ResolvedModule};
use sass_parser::syntax::{GreenNode, NodeOrToken, SyntaxNode};
use sass_parser::syntax_kind::SyntaxKind;
use sass_parser::text_range::TextRange;
use sass_parser::vfs::OsFileSystem;
use tower_lsp_server::ls_types::Uri;

use crate::builtins;
use crate::config::RuntimeConfig;
use crate::symbols::{self, FileSymbols};
use crate::syntax::Syntax;

/// Namespace binding for an `@use` rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Namespace {
    /// `@use "x" as name` or default (last path segment).
    Named(String),
    /// `@use "x" as *` — members merge into current scope.
    Star,
}

/// Visibility constraints from `@forward` show/hide/prefix clauses.
#[derive(Debug, Clone, Default)]
pub struct ForwardVisibility {
    pub show: Option<Vec<String>>,
    pub hide: Option<Vec<String>>,
    pub prefix: Option<String>,
}

/// A resolved import edge in the module graph.
#[derive(Debug, Clone)]
pub struct ImportEdge {
    pub target: Uri,
    pub namespace: Namespace,
    pub kind: ImportKind,
    pub visibility: ForwardVisibility,
}

/// Parsed + analyzed info for a single file.
/// Symbols and line index are always retained. Both the green tree and
/// source text may be evicted by their respective LRU caches to cap memory.
/// The green tree is re-parsed on demand from `source_text`; source text
/// is reconstructed on demand from the green tree via `green.text()`.
/// Invariant: at least one of `green` or `source_text` is always `Some`.
#[derive(Debug, Clone)]
pub struct ModuleInfo {
    pub syntax: Syntax,
    pub symbols: Arc<FileSymbols>,
    pub green: Option<GreenNode>,
    pub line_index: sass_parser::line_index::LineIndex,
    pub source_text: Option<String>,
    /// True if the file uses `@import` or `meta.load-css()`, which merge scopes
    /// in ways the module graph cannot fully track.
    pub has_legacy_import: bool,
    /// True if the file has `@use`/`@forward` imports that could not be resolved.
    pub has_unresolved_use: bool,
    /// Distinct for every `index_file` call, so a tree re-parsed from an older
    /// source is never cached over a newer one.
    pub generation: u64,
    /// URL ranges of the imports that do not resolve and that the resolver could
    /// have found, so are reported as missing stylesheets.
    pub missing_imports: Vec<TextRange>,
}

enum CachedGreen {
    Tree(GreenNode),
    Evicted {
        generation: u64,
        syntax: Syntax,
        source: String,
    },
}

/// Cross-file dependency graph for the SCSS workspace.
pub struct ModuleGraph {
    files: DashMap<Uri, ModuleInfo>,
    edges: DashMap<Uri, Vec<ImportEdge>>,
    resolver: RwLock<Arc<ModuleResolver<OsFileSystem>>>,
    builtin_symbols: DashMap<String, Vec<symbols::Symbol>>,
    prepend_imports: RwLock<Vec<String>>,
    /// Canonicalized roots that bound filesystem reads (workspace + `load_paths` + alias targets).
    allowed_roots: RwLock<Vec<PathBuf>>,
    /// LRU order for green tree eviction (front = most recently used).
    tree_lru: Mutex<VecDeque<Uri>>,
    /// LRU order for source text eviction (front = most recently used).
    source_lru: Mutex<VecDeque<Uri>>,
    next_generation: AtomicU64,
    runtime_config: Arc<RuntimeConfig>,
    /// The stylesheet entries of each `package.json` read so far, with the
    /// modification time and length they were read at.
    package_manifests: Mutex<HashMap<PathBuf, CachedManifest>>,
    /// How many times a `package.json` was read and parsed.
    #[cfg(test)]
    manifest_reads: std::sync::atomic::AtomicUsize,
}

impl ModuleGraph {
    pub fn new(runtime_config: Arc<RuntimeConfig>) -> Self {
        Self {
            files: DashMap::new(),
            edges: DashMap::new(),
            resolver: RwLock::new(Arc::new(ModuleResolver::new())),
            builtin_symbols: DashMap::new(),
            prepend_imports: RwLock::new(Vec::new()),
            allowed_roots: RwLock::new(Vec::new()),
            tree_lru: Mutex::new(VecDeque::new()),
            source_lru: Mutex::new(VecDeque::new()),
            next_generation: AtomicU64::new(0),
            runtime_config,
            package_manifests: Mutex::new(HashMap::new()),
            #[cfg(test)]
            manifest_reads: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Set prepend imports (called once from `initialize`).
    pub fn set_prepend_imports(&self, imports: Vec<String>) {
        let mut guard = self
            .prepend_imports
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = imports;
    }

    /// Set allowed filesystem roots. Resolved paths outside these roots are rejected.
    pub fn set_allowed_roots(&self, roots: Vec<PathBuf>) {
        let canonical: Vec<PathBuf> = roots
            .into_iter()
            .filter_map(|r| std::fs::canonicalize(&r).ok())
            .collect();
        let mut guard = self
            .allowed_roots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = canonical;
    }

    /// Check if a path is under one of the allowed roots.
    /// Returns `true` if no roots are configured (permissive fallback).
    fn is_path_allowed(&self, path: &Path) -> bool {
        let roots = self
            .allowed_roots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if roots.is_empty() {
            return true;
        }
        // Try canonicalizing the full path first; if the file doesn't exist yet,
        // canonicalize the parent directory and append the file name.
        let canonical = std::fs::canonicalize(path).or_else(|_| {
            path.parent()
                .and_then(|p| std::fs::canonicalize(p).ok())
                .map(|p| p.join(path.file_name().unwrap_or_default()))
                .ok_or(std::io::ErrorKind::NotFound)
        });
        let Ok(canonical) = canonical else {
            return false;
        };
        roots.iter().any(|root| canonical.starts_with(root))
    }

    /// Replace the resolver with a configured one (called once from `initialize`).
    pub fn set_resolver(&self, resolver: ModuleResolver<OsFileSystem>) {
        let mut guard = self
            .resolver
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Arc::new(resolver);
    }

    /// Move a URI to the front of the tree LRU list (most recently used).
    fn touch_tree_lru(&self, uri: &Uri) {
        let mut lru = self
            .tree_lru
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = lru.iter().position(|u| u == uri) {
            lru.remove(pos);
        }
        lru.push_front(uri.clone());
    }

    /// Move a URI to the front of the source LRU list (most recently used).
    fn touch_source_lru(&self, uri: &Uri) {
        let mut lru = self
            .source_lru
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = lru.iter().position(|u| u == uri) {
            lru.remove(pos);
        }
        lru.push_front(uri.clone());
    }

    /// Evict green trees from files beyond the LRU limit.
    /// Never evicts a green tree if the file's `source_text` is also evicted.
    fn evict_trees(&self) {
        let mut lru = self
            .tree_lru
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut kept = Vec::new();
        while lru.len() > self.runtime_config.max_cached_trees() {
            let Some(evicted_uri) = lru.pop_back() else {
                break;
            };
            if let Some(mut info) = self.files.get_mut(&evicted_uri) {
                if info.source_text.is_some() {
                    info.green = None;
                } else {
                    kept.push(evicted_uri);
                }
            }
        }
        for uri in kept {
            lru.push_back(uri);
        }
    }

    /// Evict source text from files beyond the LRU limit.
    /// Never evicts source text if the file's green tree is also evicted.
    fn evict_sources(&self) {
        let mut lru = self
            .source_lru
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut kept = Vec::new();
        while lru.len() > self.runtime_config.max_cached_sources() {
            let Some(evicted_uri) = lru.pop_back() else {
                break;
            };
            if let Some(mut info) = self.files.get_mut(&evicted_uri) {
                if info.green.is_some() {
                    info.source_text = None;
                } else {
                    kept.push(evicted_uri);
                }
            }
        }
        for uri in kept {
            lru.push_back(uri);
        }
    }

    /// Get the green tree for a URI, re-parsing from stored source if evicted.
    /// The parser (SCSS or indented Sass) is the one the file was indexed with.
    fn get_or_reparse_green(&self, uri: &Uri) -> Option<GreenNode> {
        let (generation, syntax, source) = match self.cached_green(uri)? {
            CachedGreen::Tree(green) => return Some(green),
            CachedGreen::Evicted {
                generation,
                syntax,
                source,
            } => (generation, syntax, source),
        };
        let (green, _) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| syntax.parse(&source)))
                .ok()?;
        Some(self.store_reparsed(uri, generation, green))
    }

    /// The stored tree, or the stored source to re-parse it from. Parsing happens
    /// with no guard held, so `index_file` may replace the entry meanwhile.
    fn cached_green(&self, uri: &Uri) -> Option<CachedGreen> {
        let info = self.files.get(uri)?;
        if let Some(green) = &info.green {
            return Some(CachedGreen::Tree(green.clone()));
        }
        // Invariant: source_text is Some when green is None.
        Some(CachedGreen::Evicted {
            generation: info.generation,
            syntax: info.syntax,
            source: info.source_text.clone()?,
        })
    }

    /// Cache a tree re-parsed from the source `cached_green` returned for
    /// `generation`, and return the tree the caller should use.
    fn store_reparsed(&self, uri: &Uri, generation: u64, green: GreenNode) -> GreenNode {
        {
            let Some(mut info) = self.files.get_mut(uri) else {
                return green;
            };
            if info.generation != generation {
                return green;
            }
            if let Some(cached) = &info.green {
                return cached.clone();
            }
            info.green = Some(green.clone());
        }
        self.touch_tree_lru(uri);
        self.evict_trees();
        green
    }

    /// Whether the file is indexed.
    pub fn contains(&self, uri: &Uri) -> bool {
        self.files.contains_key(uri)
    }

    /// Total number of indexed files.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Number of files currently holding a green tree in memory.
    pub fn cached_tree_count(&self) -> usize {
        self.files.iter().filter(|e| e.green.is_some()).count()
    }

    /// Index a file: parse if needed, collect symbols and resolve imports.
    /// `open_docs` provides in-memory text for open documents (takes priority over disk).
    pub fn index_file(
        &self,
        uri: &Uri,
        syntax: Syntax,
        green: GreenNode,
        symbols: Arc<FileSymbols>,
        line_index: sass_parser::line_index::LineIndex,
        source_text: String,
    ) {
        let root = SyntaxNode::new_root(green.clone());
        let import_refs = imports::collect_imports(&root);
        let has_legacy_import = import_refs
            .iter()
            .any(|r| r.kind == ImportKind::Import || r.kind == ImportKind::LoadCss);

        self.files.insert(
            uri.clone(),
            ModuleInfo {
                syntax,
                symbols,
                green: Some(green),
                line_index,
                source_text: Some(source_text),
                has_legacy_import,
                has_unresolved_use: false, // updated after resolution loop below
                generation: self.next_generation.fetch_add(1, Ordering::Relaxed),
                missing_imports: Vec::new(),
            },
        );
        self.touch_tree_lru(uri);
        self.touch_source_lru(uri);
        self.evict_trees();
        self.evict_sources();
        let base_path = uri_to_path(uri);

        let mut resolved_edges = Vec::new();
        let mut has_unresolved_use = false;
        let mut missing_imports = Vec::new();

        for import_ref in &import_refs {
            if import_ref.kind == ImportKind::LoadCss {
                continue;
            }

            let Some(base) = &base_path else { continue };
            // Scope the guard to the resolve call: index_dependency below recurses
            // into index_file, and a recursive read lock can deadlock against
            // set_resolver waiting to write.
            let (resolved, package) =
                self.resolve_url_with_package(&import_ref.path, base, import_ref.kind);

            if let Ok(ResolvedModule::File(target_path)) = resolved {
                let target_uri = path_to_uri(&target_path);
                let namespace = extract_namespace(&root, import_ref);
                let visibility = if import_ref.kind == ImportKind::Forward {
                    extract_forward_visibility(&root, import_ref)
                } else {
                    ForwardVisibility::default()
                };

                self.index_dependency(&target_uri, &target_path);

                resolved_edges.push(ImportEdge {
                    target: target_uri,
                    namespace,
                    kind: import_ref.kind,
                    visibility,
                });
            } else if let Ok(ResolvedModule::Builtin(builtin)) = resolved {
                let name = builtin.name();
                if let Some(syms) = builtins::builtin_symbols(name) {
                    self.builtin_symbols.entry(name.to_owned()).or_insert(syms);
                    let target_uri: Uri = builtins::builtin_uri(name).parse().unwrap();
                    let namespace = extract_namespace(&root, import_ref);
                    resolved_edges.push(ImportEdge {
                        target: target_uri,
                        namespace,
                        kind: import_ref.kind,
                        visibility: ForwardVisibility::default(),
                    });
                }
            } else {
                if import_ref.kind == ImportKind::Use || import_ref.kind == ImportKind::Forward {
                    has_unresolved_use = true;
                }
                let missing = match resolved {
                    Err(ResolveError::UnknownBuiltin(_)) => true,
                    Err(ResolveError::NotFound(_)) => {
                        !import_ref.plain_css
                            && is_resolvable_url(&import_ref.path)
                            && package == PackageLookup::Absent
                    }
                    Ok(_) => false,
                };
                if missing {
                    missing_imports.push(import_ref.path_range);
                }
            }
        }

        // Inject synthetic edges for prepend imports (@use ... as *)
        let prepend = self
            .prepend_imports
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for spec in &prepend {
            if let Some(base) = &base_path {
                let resolved = {
                    let resolver = self
                        .resolver
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    resolver.resolve(spec, base)
                };
                if let Ok(ResolvedModule::File(target_path)) = resolved {
                    let target_uri = path_to_uri(&target_path);
                    self.index_dependency(&target_uri, &target_path);
                    resolved_edges.push(ImportEdge {
                        target: target_uri,
                        namespace: Namespace::Star,
                        kind: ImportKind::Use,
                        visibility: ForwardVisibility::default(),
                    });
                }
            }
        }

        self.edges.insert(uri.clone(), resolved_edges);

        if (has_unresolved_use || !missing_imports.is_empty())
            && let Some(mut info) = self.files.get_mut(uri)
        {
            info.has_unresolved_use = has_unresolved_use;
            info.missing_imports = missing_imports;
        }
    }

    /// URL ranges of the file's imports that name a stylesheet that does not exist,
    /// unless the settings turn that report off.
    pub fn missing_imports(&self, uri: &Uri) -> Vec<TextRange> {
        if !self.runtime_config.report_unresolved_imports() {
            return Vec::new();
        }
        self.files
            .get(uri)
            .map(|info| info.missing_imports.clone())
            .unwrap_or_default()
    }

    /// Whether some `@use`, `@forward` or `@import` of the file does not resolve,
    /// so a new file or a settings change may change what it loads.
    pub fn has_unresolved_paths(&self, uri: &Uri) -> bool {
        self.files
            .get(uri)
            .is_some_and(|info| info.has_unresolved_use || !info.missing_imports.is_empty())
    }

    /// Check if a file has `@import` or `meta.load-css()` — these can provide
    /// definitions from unindexed sources, so undefined-reference warnings
    /// should be suppressed.
    pub fn has_unresolved_imports(&self, uri: &Uri) -> bool {
        self.files
            .get(uri)
            .is_some_and(|info| info.has_legacy_import || info.has_unresolved_use)
    }

    /// Find all files that directly import the given URI.
    pub fn dependents_of(&self, uri: &Uri) -> Vec<Uri> {
        let mut result = Vec::new();
        for entry in &self.edges {
            if entry.value().iter().any(|edge| &edge.target == uri) {
                result.push(entry.key().clone());
            }
        }
        result
    }

    /// Remove a file from the graph (used by file watcher for deleted files).
    pub fn remove_file(&self, uri: &Uri) {
        self.files.remove(uri);
        self.edges.remove(uri);
        let mut tree_lru = self
            .tree_lru
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = tree_lru.iter().position(|u| u == uri) {
            tree_lru.remove(pos);
        }
        drop(tree_lru);
        let mut src_lru = self
            .source_lru
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = src_lru.iter().position(|u| u == uri) {
            src_lru.remove(pos);
        }
    }

    /// Resolve a qualified name (`namespace.$name` or `namespace.func()`)
    /// from a given source file. Returns the target URI and matching Symbol.
    /// Resolve a reference — dispatches to `resolve_qualified` or `resolve_unqualified`
    /// depending on whether a namespace is present.
    pub fn resolve_reference(
        &self,
        from: &Uri,
        namespace: Option<&str>,
        name: &str,
        kind: symbols::SymbolKind,
    ) -> Option<(Uri, symbols::Symbol)> {
        if let Some(ns) = namespace {
            self.resolve_qualified(from, ns, name, kind)
        } else {
            self.resolve_unqualified(from, name, kind)
        }
    }

    pub fn resolve_qualified(
        &self,
        from: &Uri,
        namespace: &str,
        name: &str,
        kind: symbols::SymbolKind,
    ) -> Option<(Uri, symbols::Symbol)> {
        // Clone the edges out: find_in_module below re-enters `self.files` and
        // `self.edges`, and holding a shard guard across it can deadlock against
        // the worker inserting into the same shard.
        let edges: Vec<ImportEdge> = self.edges.get(from).map(|e| e.value().clone())?;
        for edge in &edges {
            let ns_match = match &edge.namespace {
                Namespace::Named(n) => n == namespace,
                Namespace::Star => false, // star imports don't use namespace prefix
            };
            if !ns_match {
                continue;
            }
            let mut visited = HashSet::new();
            if let Some(result) = self.find_in_module(&edge.target, name, Some(kind), &mut visited)
            {
                return Some(result);
            }
        }
        None
    }

    /// Resolve an unqualified name from a given source file.
    /// Searches: local definitions, then `@use ... as *` imports, then `@import` imports.
    pub fn resolve_unqualified(
        &self,
        from: &Uri,
        name: &str,
        kind: symbols::SymbolKind,
    ) -> Option<(Uri, symbols::Symbol)> {
        // 1. Local definitions
        if let Some(info) = self.files.get(from)
            && let Some(sym) = info
                .symbols
                .definitions
                .iter()
                .find(|s| s.name == name && s.kind == kind)
        {
            return Some((from.clone(), sym.clone()));
        }

        // 2. Star imports and @import (merged scope). Clone the edges out: the
        // recursive find_in_module call below re-enters `self.files` and
        // `self.edges`, and holding a shard guard across it can deadlock against
        // the worker inserting into the same shard.
        let edges: Vec<ImportEdge> = self.edges.get(from).map(|e| e.value().clone())?;
        for edge in &edges {
            let is_merged =
                matches!(edge.namespace, Namespace::Star) || edge.kind == ImportKind::Import;
            if !is_merged {
                continue;
            }
            let mut visited = HashSet::new();
            if let Some(result) = self.find_in_module(&edge.target, name, Some(kind), &mut visited)
            {
                return Some(result);
            }
        }

        None
    }

    /// Collect all symbols visible from a given file (for completions).
    /// Returns `(namespace_prefix, uri, symbol)` triples.
    pub fn visible_symbols(&self, from: &Uri) -> Vec<(Option<String>, Uri, symbols::Symbol)> {
        let mut result = Vec::new();

        // Local definitions
        if let Some(info) = self.files.get(from) {
            for sym in &info.symbols.definitions {
                result.push((None, from.clone(), sym.clone()));
            }
        }

        // Imported symbols. Clone the edges out: collect_module_symbols below
        // recurses into `self.edges`, and holding a shard guard across it can
        // deadlock against the worker inserting into the same shard.
        let edges: Vec<ImportEdge> = self
            .edges
            .get(from)
            .map(|e| e.value().clone())
            .unwrap_or_default();
        let mut visited = HashSet::new();
        for edge in &edges {
            let prefix = match &edge.namespace {
                Namespace::Named(n) => Some(n.clone()),
                Namespace::Star => None,
            };
            // @import merges into scope (no prefix)
            let prefix = if edge.kind == ImportKind::Import {
                None
            } else {
                prefix
            };
            self.collect_module_symbols(&edge.target, prefix.as_deref(), &mut result, &mut visited);
        }

        result
    }

    fn find_in_module(
        &self,
        uri: &Uri,
        name: &str,
        kind: Option<symbols::SymbolKind>,
        visited: &mut HashSet<Uri>,
    ) -> Option<(Uri, symbols::Symbol)> {
        if !visited.insert(uri.clone()) {
            return None;
        }

        // Builtin modules
        if let Some(module) = builtins::builtin_name_from_uri(uri.as_str()) {
            if let Some(syms) = self.builtin_symbols.get(module) {
                let found = syms
                    .iter()
                    .find(|s| s.name == name && kind.is_none_or(|k| s.kind == k));
                if let Some(sym) = found {
                    return Some((uri.clone(), sym.clone()));
                }
            }
            return None;
        }

        // Direct definitions
        if let Some(info) = self.files.get(uri) {
            let found = info
                .symbols
                .definitions
                .iter()
                .find(|s| s.name == name && kind.is_none_or(|k| s.kind == k));
            if let Some(sym) = found {
                return Some((uri.clone(), sym.clone()));
            }
        }

        // Follow @forward edges with visibility filtering. The edges are cloned out
        // of the map first: holding a shard guard across the recursion below can
        // deadlock against the worker inserting into `edges`.
        let edges: Vec<ImportEdge> = self
            .edges
            .get(uri)
            .map(|e| e.value().clone())
            .unwrap_or_default();
        for edge in &edges {
            if edge.kind == ImportKind::Forward {
                // Strip prefix if present
                let search_name = if let Some(pfx) = &edge.visibility.prefix {
                    let Some(stripped) = name.strip_prefix(pfx.as_str()) else {
                        continue;
                    };
                    stripped
                } else {
                    name
                };

                if !is_visible(&edge.visibility, search_name) {
                    continue;
                }

                if let Some(result) = self.find_in_module(&edge.target, search_name, kind, visited)
                {
                    return Some(result);
                }
            }
        }

        None
    }

    fn collect_module_symbols(
        &self,
        uri: &Uri,
        ns_prefix: Option<&str>,
        result: &mut Vec<(Option<String>, Uri, symbols::Symbol)>,
        visited: &mut HashSet<Uri>,
    ) {
        self.collect_module_symbols_filtered(
            uri,
            ns_prefix,
            &ForwardVisibility::default(),
            result,
            visited,
        );
    }

    fn collect_module_symbols_filtered(
        &self,
        uri: &Uri,
        ns_prefix: Option<&str>,
        vis: &ForwardVisibility,
        result: &mut Vec<(Option<String>, Uri, symbols::Symbol)>,
        visited: &mut HashSet<Uri>,
    ) {
        if !visited.insert(uri.clone()) {
            return;
        }

        // Builtin modules
        if let Some(module) = builtins::builtin_name_from_uri(uri.as_str()) {
            if let Some(syms) = self.builtin_symbols.get(module) {
                for sym in syms.value() {
                    if !is_visible(vis, &sym.name) {
                        continue;
                    }
                    let mut sym_clone = sym.clone();
                    if let Some(pfx) = &vis.prefix {
                        sym_clone.name = format!("{pfx}{}", sym.name);
                    }
                    result.push((ns_prefix.map(String::from), uri.clone(), sym_clone));
                }
            }
            return;
        }

        if let Some(info) = self.files.get(uri) {
            for sym in &info.symbols.definitions {
                if !is_visible(vis, &sym.name) {
                    continue;
                }
                let mut sym_clone = sym.clone();
                if let Some(pfx) = &vis.prefix {
                    sym_clone.name = format!("{pfx}{}", sym.name);
                }
                result.push((ns_prefix.map(String::from), uri.clone(), sym_clone));
            }
        }

        // Clone the edges out: collect_module_symbols_filtered recurses back into
        // `self.edges`, and holding a shard guard across that can deadlock against
        // the worker inserting into the same shard.
        let edges: Vec<ImportEdge> = self
            .edges
            .get(uri)
            .map(|e| e.value().clone())
            .unwrap_or_default();
        for edge in &edges {
            if edge.kind == ImportKind::Forward {
                self.collect_module_symbols_filtered(
                    &edge.target,
                    ns_prefix,
                    &edge.visibility,
                    result,
                    visited,
                );
            }
        }
    }

    pub fn line_index(&self, uri: &Uri) -> Option<sass_parser::line_index::LineIndex> {
        self.files.get(uri).map(|info| info.line_index.clone())
    }

    /// Get the source text for a URI. Reconstructs from the green tree if evicted,
    /// and caches the result to avoid repeated reconstruction.
    pub fn source_text(&self, uri: &Uri) -> Option<String> {
        {
            let info = self.files.get(uri)?;
            if let Some(src) = &info.source_text {
                return Some(src.clone());
            }
        }
        // Reconstruct from green tree and cache back.
        let mut info = self.files.get_mut(uri)?;
        // Double-check after re-acquiring (another thread may have filled it).
        if let Some(src) = &info.source_text {
            return Some(src.clone());
        }
        let green = info.green.as_ref()?;
        let root = SyntaxNode::new_root(green.clone());
        let text = root.text().to_string();
        info.source_text = Some(text.clone());
        Some(text)
    }

    pub fn get_symbols(&self, uri: &Uri) -> Option<std::sync::Arc<symbols::FileSymbols>> {
        self.files.get(uri).map(|info| info.symbols.clone())
    }

    pub fn get_green(&self, uri: &Uri) -> Option<GreenNode> {
        self.get_or_reparse_green(uri)
    }

    pub fn all_symbols(&self) -> Vec<(Uri, symbols::Symbol)> {
        let mut result = Vec::new();
        for entry in &self.files {
            for sym in &entry.value().symbols.definitions {
                result.push((entry.key().clone(), sym.clone()));
            }
        }
        result
    }

    /// Resolve an import specifier from a given file URI.
    /// Returns the target file URI if resolution succeeds.
    pub fn resolve_import(&self, from: &Uri, spec: &str, kind: ImportKind) -> Option<Uri> {
        let base = uri_to_path(from)?;
        match self.resolve_url(spec, &base, kind) {
            Ok(ResolvedModule::File(path)) => Some(path_to_uri(&path)),
            _ => None,
        }
    }

    /// Resolve the URL of an import of `kind` in the file at `base`. Beyond what the
    /// resolver finds, a bare package name loads the stylesheet its `package.json`
    /// names, as bundlers do.
    fn resolve_url(
        &self,
        url: &str,
        base: &Path,
        kind: ImportKind,
    ) -> Result<ResolvedModule, ResolveError> {
        self.resolve_url_with_package(url, base, kind).0
    }

    /// [`Self::resolve_url`], and the package lookup made for a URL the resolver did
    /// not find, `Absent` if none was made, so that a caller need not repeat it.
    fn resolve_url_with_package(
        &self,
        url: &str,
        base: &Path,
        kind: ImportKind,
    ) -> (Result<ResolvedModule, ResolveError>, PackageLookup) {
        // Scoped: index_dependency recurses into index_file, and a recursive read
        // lock can deadlock against set_resolver waiting to write.
        let resolved = {
            let resolver = self
                .resolver
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if kind == ImportKind::Import {
                resolver.resolve_for_import(url, base)
            } else {
                resolver.resolve(url, base)
            }
        };
        if !matches!(resolved, Err(ResolveError::NotFound(_))) {
            return (resolved, PackageLookup::Absent);
        }
        match self.lookup_package(url, base) {
            PackageLookup::Entry(path) => (
                Ok(ResolvedModule::File(path.clone())),
                PackageLookup::Entry(path),
            ),
            package => (resolved, package),
        }
    }

    /// Look `url` up as a package in the nearest `node_modules` holding its first
    /// segment (two for a scoped `@scope/name`). For the bare name, the entry is the
    /// `sass` or `style` condition of `exports`, else the `sass` or `style` field.
    fn lookup_package(&self, url: &str, base: &Path) -> PackageLookup {
        let Some((name, subpath)) = package_name(url) else {
            return PackageLookup::Absent;
        };
        let mut dir = base.parent();
        while let Some(current) = dir {
            let package_dir = current.join("node_modules").join(name);
            if package_dir.is_dir() {
                if !subpath.is_empty() || !self.is_path_allowed(&package_dir) {
                    return PackageLookup::Installed;
                }
                return self
                    .package_entry(&package_dir, base)
                    .map_or(PackageLookup::Installed, PackageLookup::Entry);
            }
            dir = current.parent();
        }
        PackageLookup::Absent
    }

    fn package_entry(&self, package_dir: &Path, base: &Path) -> Option<PathBuf> {
        let entries = self.manifest_entries(&package_dir.join("package.json"))?;
        for entry in entries.iter() {
            let path = package_dir.join(entry.trim_start_matches("./"));
            if path.is_file() {
                return Some(path);
            }
            let resolved = {
                let resolver = self
                    .resolver
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                resolver.resolve(path.to_str()?, base)
            };
            if let Ok(ResolvedModule::File(found)) = resolved {
                return Some(found);
            }
        }
        None
    }

    /// The stylesheet entries `manifest` names, in the order they are tried: the
    /// `sass` and `style` conditions of `exports`, then the `sass` and `style`
    /// fields. Cached until the file's modification time or length changes, since
    /// the editor's file watcher does not report changes inside `node_modules`.
    fn manifest_entries(&self, manifest: &Path) -> Option<Arc<[String]>> {
        const MAX_CACHED_MANIFESTS: usize = 1024;

        let stamp = std::fs::metadata(manifest)
            .ok()
            .map(|meta| (meta.modified().ok(), meta.len()));
        let mut cache = self
            .package_manifests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(stamp) = stamp else {
            cache.remove(manifest);
            return None;
        };
        if let Some(cached) = cache.get(manifest)
            && cached.stamp == stamp
        {
            return cached.entries.clone();
        }
        drop(cache);

        #[cfg(test)]
        self.manifest_reads.fetch_add(1, Ordering::Relaxed);
        let entries = std::fs::read_to_string(manifest)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .map(|manifest| {
                let exports = manifest.get("exports");
                let exports = exports.and_then(|e| e.get(".")).or(exports);
                ["sass", "style"]
                    .into_iter()
                    .filter_map(|c| exports.and_then(|e| e.get(c)))
                    .chain(
                        ["sass", "style"]
                            .into_iter()
                            .filter_map(|f| manifest.get(f)),
                    )
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect::<Arc<[String]>>()
            });

        let mut cache = self
            .package_manifests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= MAX_CACHED_MANIFESTS {
            cache.clear();
        }
        cache.insert(
            manifest.to_path_buf(),
            CachedManifest {
                stamp,
                entries: entries.clone(),
            },
        );
        entries
    }

    /// Provide completion items for `@use "` / `@forward "` import paths.
    /// Returns built-in module names and relative/load-path SCSS files,
    /// navigating into subdirectories when the partial contains `/`.
    pub fn complete_use_paths(
        &self,
        from: &Uri,
        partial: &str,
    ) -> Vec<tower_lsp_server::ls_types::CompletionItem> {
        use tower_lsp_server::ls_types::{CompletionItem, CompletionItemKind};

        let mut items = Vec::new();

        // Split partial into directory prefix and name filter.
        // e.g. "@sass/" → dir_prefix="@sass", name_filter=""
        // e.g. "@sass/col" → dir_prefix="@sass", name_filter="col"
        // e.g. "sass:" → dir_prefix="", name_filter="sass:"
        let (dir_prefix, name_filter) = match partial.rfind('/') {
            Some(pos) => (&partial[..pos], &partial[pos + 1..]),
            None => ("", partial),
        };

        // Built-in modules (only when at top level)
        if dir_prefix.is_empty() {
            let builtins = ["math", "color", "list", "map", "selector", "string", "meta"];
            for name in &builtins {
                let label = format!("sass:{name}");
                if name_filter.is_empty() || label.starts_with(name_filter) {
                    items.push(CompletionItem {
                        label,
                        kind: Some(CompletionItemKind::MODULE),
                        sort_text: Some(format!("1_{name}")),
                        ..CompletionItem::default()
                    });
                }
            }
        }

        // Relative SCSS files from the file's directory
        let Some(base_path) = uri_to_path(from) else {
            return items;
        };
        let Some(file_dir) = base_path.parent() else {
            return items;
        };

        let resolver = self
            .resolver
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Check if dir_prefix matches an import alias (e.g. "@sass" or "@sass/sub").
        let mut alias_matched = false;
        if !dir_prefix.is_empty() {
            for (prefix, targets) in resolver.import_aliases() {
                // "@sass" matches "@sass", "@sass/sub" matches "@sass" with rest="sub"
                if let Some(rest) = dir_prefix.strip_prefix(prefix.as_str()) {
                    if !rest.is_empty() && !rest.starts_with('/') {
                        continue; // "@sass-utils" must not match "@sass"
                    }
                    let rest = rest.strip_prefix('/').unwrap_or(rest);
                    alias_matched = true;
                    for target in targets {
                        let scan_dir = if rest.is_empty() {
                            target.clone()
                        } else {
                            target.join(rest)
                        };
                        Self::scan_dir_for_completions(
                            &scan_dir,
                            dir_prefix,
                            name_filter,
                            None,
                            &mut items,
                        );
                    }
                }
            }
        }

        // Also offer alias prefixes when at top level
        if dir_prefix.is_empty() {
            for (prefix, _) in resolver.import_aliases() {
                if name_filter.is_empty() || prefix.starts_with(name_filter) {
                    items.push(CompletionItem {
                        label: prefix.clone(),
                        kind: Some(CompletionItemKind::FOLDER),
                        sort_text: Some(format!("0_{prefix}")),
                        ..CompletionItem::default()
                    });
                }
            }
        }

        // Scan relative to file directory (skip if alias already handled dir_prefix)
        if !alias_matched {
            let scan_dir = if dir_prefix.is_empty() {
                file_dir.to_path_buf()
            } else {
                file_dir.join(dir_prefix)
            };
            Self::scan_dir_for_completions(
                &scan_dir,
                dir_prefix,
                name_filter,
                Some(&base_path),
                &mut items,
            );
        }

        // Also scan load_paths (skip if alias already handled dir_prefix)
        if !alias_matched {
            for load_path in resolver.load_paths() {
                let scan_dir = if dir_prefix.is_empty() {
                    load_path.clone()
                } else {
                    load_path.join(dir_prefix)
                };
                Self::scan_dir_for_completions(
                    &scan_dir,
                    dir_prefix,
                    name_filter,
                    None,
                    &mut items,
                );
            }
        }

        // Deduplicate by label
        items.sort_by(|a, b| a.label.cmp(&b.label));
        items.dedup_by(|a, b| a.label == b.label);
        items
    }

    fn scan_dir_for_completions(
        dir: &std::path::Path,
        dir_prefix: &str,
        name_filter: &str,
        exclude: Option<&std::path::Path>,
        items: &mut Vec<tower_lsp_server::ls_types::CompletionItem>,
    ) {
        use tower_lsp_server::ls_types::{CompletionItem, CompletionItemKind};

        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };

        let label_prefix = if dir_prefix.is_empty() {
            String::new()
        } else {
            format!("{dir_prefix}/")
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if exclude.is_some_and(|ex| path == ex) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };

            if path.is_dir() {
                if name_filter.is_empty() || name.starts_with(name_filter) {
                    let label = format!("{label_prefix}{name}");
                    items.push(CompletionItem {
                        label: label.clone(),
                        kind: Some(CompletionItemKind::FOLDER),
                        sort_text: Some(format!("0_{label}")),
                        ..CompletionItem::default()
                    });
                }
            } else if is_scss_sass_or_css(name) {
                let stem = name.strip_prefix('_').unwrap_or(name);
                let stem = stem
                    .strip_suffix(".scss")
                    .or_else(|| stem.strip_suffix(".sass"))
                    .or_else(|| stem.strip_suffix(".css"))
                    .unwrap_or(stem);
                if name_filter.is_empty() || stem.starts_with(name_filter) {
                    let label = format!("{label_prefix}{stem}");
                    items.push(CompletionItem {
                        label: label.clone(),
                        kind: Some(CompletionItemKind::FILE),
                        sort_text: Some(format!("0_{label}")),
                        ..CompletionItem::default()
                    });
                }
            }
        }
    }

    /// Find all references to a symbol across the entire workspace.
    ///
    /// O(files × refs) — iterates all indexed files and checks each reference.
    /// Namespace-qualified references come from the per-file index built during
    /// symbol collection; unqualified ones are still resolved on the fly. No index
    /// keyed by target symbol exists, so the scan is linear in workspace size —
    /// acceptable for typical SCSS workspaces (hundreds of files).
    pub fn find_all_references(
        &self,
        target_uri: &Uri,
        target_name: &str,
        target_kind: symbols::SymbolKind,
        include_declaration: bool,
    ) -> Vec<(Uri, TextRange)> {
        let mut results = Vec::new();
        let ref_kind = target_kind;

        // Collect URIs + symbol-level matches first (releases DashMap shard locks).
        let file_uris: Vec<Uri> = self.files.iter().map(|e| e.key().clone()).collect();

        for file_uri in &file_uris {
            // Clone the Arc out of the map: resolve_unqualified and resolve_qualified
            // below both re-enter `self.files`, and holding a shard guard across them
            // can deadlock against the worker inserting into the same shard.
            let file_symbols = self
                .files
                .get(file_uri)
                .map(|info| Arc::clone(&info.symbols));
            if let Some(info) = &file_symbols {
                // Include declaration if requested
                if include_declaration
                    && file_uri == target_uri
                    && let Some(sym) = info
                        .definitions
                        .iter()
                        .find(|s| s.name == target_name && s.kind == target_kind)
                {
                    results.push((target_uri.clone(), sym.selection_range));
                }

                // Check unqualified references from SymbolRef
                for sym_ref in &info.references {
                    if sym_ref.name != target_name || sym_ref.kind != ref_kind {
                        continue;
                    }
                    if let Some((resolved_uri, _)) =
                        self.resolve_unqualified(file_uri, &sym_ref.name, target_kind)
                        && &resolved_uri == target_uri
                    {
                        results.push((file_uri.clone(), sym_ref.selection_range));
                    }
                }
            }

            // Check namespace-qualified references from the pre-built index.
            for ns_ref in file_symbols.iter().flat_map(|s| s.namespace_refs.iter()) {
                if ns_ref.name != target_name || ns_ref.kind != target_kind {
                    continue;
                }
                if let Some((resolved_uri, _)) =
                    self.resolve_qualified(file_uri, &ns_ref.namespace, &ns_ref.name, target_kind)
                    && &resolved_uri == target_uri
                {
                    results.push((file_uri.clone(), ns_ref.range));
                }
            }
        }

        results
    }

    /// Check if renaming a symbol to `new_name` would conflict with an
    /// existing definition of the same kind in the target file.
    pub fn check_name_conflict(
        &self,
        target_uri: &Uri,
        new_name: &str,
        kind: symbols::SymbolKind,
    ) -> bool {
        if let Some(info) = self.files.get(target_uri) {
            return info
                .symbols
                .definitions
                .iter()
                .any(|s| s.name == new_name && s.kind == kind);
        }
        false
    }

    /// Find all `@forward ... show/hide` clauses across the workspace that
    /// mention `old_name` for the given symbol kind. Returns `(file_uri, text_range)`
    /// pairs pointing to the name token inside the show/hide list.
    pub fn find_forward_show_hide_references(
        &self,
        target_uri: &Uri,
        old_name: &str,
        kind: symbols::SymbolKind,
    ) -> Vec<(Uri, TextRange)> {
        let mut results = Vec::new();

        // Snapshot the edges before iterating: `for entry in &self.edges` holds a
        // read guard on the current shard for as long as it takes to process every
        // entry in that shard, and forward_reaches below re-enters `self.edges` —
        // if it lands on the same shard, that can deadlock against the worker
        // inserting into it.
        let all_edges: Vec<(Uri, Vec<ImportEdge>)> = self
            .edges
            .iter()
            .map(|e| (e.key().clone(), e.value().clone()))
            .collect();

        for (file_uri, edges) in &all_edges {
            for edge in edges {
                if edge.kind != ImportKind::Forward {
                    continue;
                }
                // Only care about forwards that eventually reach target_uri
                if !self.forward_reaches(&edge.target, target_uri) {
                    continue;
                }

                let has_name = edge
                    .visibility
                    .show
                    .as_ref()
                    .is_some_and(|list| list.iter().any(|n| n == old_name))
                    || edge
                        .visibility
                        .hide
                        .as_ref()
                        .is_some_and(|list| list.iter().any(|n| n == old_name));

                if !has_name {
                    continue;
                }

                // Walk the FORWARD_RULE CST to find the exact token range
                if let Some(green) = self.get_or_reparse_green(file_uri) {
                    let root = SyntaxNode::new_root(green);
                    let ranges = find_name_in_forward_clauses(&root, old_name, kind);
                    for range in ranges {
                        results.push((file_uri.clone(), range));
                    }
                }
            }
        }

        results
    }

    /// Check if `from` URI can reach `target` through @forward chains.
    fn forward_reaches(&self, from: &Uri, target: &Uri) -> bool {
        let mut visited = HashSet::new();
        self.forward_reaches_inner(from, target, &mut visited)
    }

    fn forward_reaches_inner(
        &self,
        current: &Uri,
        target: &Uri,
        visited: &mut HashSet<Uri>,
    ) -> bool {
        if current == target {
            return true;
        }
        if !visited.insert(current.clone()) {
            return false;
        }
        // Check if this module directly defines the symbol (it IS the target)
        // Also follow further @forward chains. Clone the edges out first: the
        // recursive call re-enters `self.edges`, and holding a shard guard across
        // it can deadlock against the worker inserting into the same shard.
        let edges: Vec<ImportEdge> = self
            .edges
            .get(current)
            .map(|e| e.value().clone())
            .unwrap_or_default();
        for edge in &edges {
            if edge.kind == ImportKind::Forward
                && self.forward_reaches_inner(&edge.target, target, visited)
            {
                return true;
            }
        }
        false
    }

    fn index_dependency(&self, uri: &Uri, path: &Path) {
        const MAX_DEPENDENCY_FILES: usize = 10_000;

        if self.files.contains_key(uri) {
            return;
        }
        if !self.is_path_allowed(path) {
            tracing::warn!(?path, "blocked path traversal outside allowed roots");
            return;
        }
        if self.files.len() >= MAX_DEPENDENCY_FILES {
            tracing::warn!(
                limit = MAX_DEPENDENCY_FILES,
                "dependency file limit reached, skipping further indexing"
            );
            return;
        }
        // Plain CSS, which Dart Sass loads as such: no Sass member is defined there, and
        // its imports are left to the browser. Nothing reads its tree, so it is not even
        // read; the module stays in the graph, as the target of the import's edge.
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("css"))
        {
            let (green, _) = sass_parser::parse_scss("");
            let line_index = sass_parser::line_index::LineIndex::new("");
            let symbols = Arc::new(FileSymbols::default());
            self.index_file(uri, Syntax::Scss, green, symbols, line_index, String::new());
            return;
        }
        let Ok(source) = std::fs::read_to_string(path) else {
            return;
        };
        let syntax = Syntax::from_path(path);
        let Some((green, _errors)) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| syntax.parse(&source))).ok()
        else {
            return;
        };
        let line_index = sass_parser::line_index::LineIndex::new(&source);
        let file_symbols = {
            let root = SyntaxNode::new_root(green.clone());
            Arc::new(symbols::collect_symbols(&root))
        };
        // Full indexing: also resolves imports so @forward chains are tracked.
        self.index_file(uri, syntax, green, file_symbols, line_index, source);
    }
}

// ── Namespace extraction ────────────────────────────────────────────

pub(crate) fn extract_namespace(root: &SyntaxNode, import_ref: &ImportRef) -> Namespace {
    if import_ref.kind == ImportKind::Import {
        return Namespace::Star;
    }

    // @forward edges are transparent re-exports — the `as prefix-*` clause
    // sets a prefix (handled in ForwardVisibility), not a namespace.
    if import_ref.kind == ImportKind::Forward {
        return Namespace::Star;
    }

    // Find the USE_RULE node at the import's range
    let node = root
        .descendants()
        .find(|n| n.kind() == SyntaxKind::USE_RULE && n.text_range() == import_ref.range);

    let Some(node) = node else {
        return default_namespace(&import_ref.path);
    };

    let tokens: Vec<_> = node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .collect();

    for (i, token) in tokens.iter().enumerate() {
        if token.kind() == SyntaxKind::IDENT
            && token.text() == "as"
            && let Some(next) = tokens.get(i + 1)
        {
            let val = if next.kind() == SyntaxKind::WHITESPACE {
                tokens.get(i + 2)
            } else {
                Some(next)
            };
            if let Some(val) = val {
                if val.kind() == SyntaxKind::STAR {
                    return Namespace::Star;
                }
                if val.kind() == SyntaxKind::IDENT {
                    return Namespace::Named(val.text().to_string());
                }
            }
        }
    }

    default_namespace(&import_ref.path)
}

/// Default namespace: last segment of the path without extension/underscore.
/// `@use "src/colors"` → `colors`
/// `@use "sass:math"` → `math`
pub(crate) fn default_namespace(path: &str) -> Namespace {
    if let Some(name) = path.strip_prefix("sass:") {
        return Namespace::Named(name.to_owned());
    }
    let segment = path.rsplit('/').next().unwrap_or(path);
    let stem = segment.strip_prefix('_').unwrap_or(segment);
    let stem = stem
        .strip_suffix(".scss")
        .or_else(|| stem.strip_suffix(".sass"))
        .or_else(|| stem.strip_suffix(".css"))
        .unwrap_or(stem);
    Namespace::Named(stem.to_owned())
}

// ── @forward visibility extraction ──────────────────────────────────

fn extract_forward_visibility(root: &SyntaxNode, import_ref: &ImportRef) -> ForwardVisibility {
    let node = root
        .descendants()
        .find(|n| n.kind() == SyntaxKind::FORWARD_RULE && n.text_range() == import_ref.range);
    let Some(node) = node else {
        return ForwardVisibility::default();
    };

    let tokens: Vec<_> = node
        .children_with_tokens()
        .filter_map(NodeOrToken::into_token)
        .collect();

    let mut vis = ForwardVisibility::default();
    let mut i = 0;

    while i < tokens.len() {
        if tokens[i].kind() == SyntaxKind::IDENT {
            match tokens[i].text() {
                "as" => {
                    // Look for IDENT + STAR (prefix-*) pattern
                    let j = skip_ws(&tokens, i + 1);
                    if j < tokens.len() && tokens[j].kind() == SyntaxKind::IDENT {
                        let k = j + 1; // no whitespace between prefix and *
                        if k < tokens.len() && tokens[k].kind() == SyntaxKind::STAR {
                            vis.prefix = Some(tokens[j].text().to_string());
                            i = k + 1;
                            continue;
                        }
                    }
                }
                "show" | "hide" => {
                    let is_show = tokens[i].text() == "show";
                    let members = parse_member_list(&tokens, i + 1);
                    if is_show {
                        vis.show = Some(members);
                    } else {
                        vis.hide = Some(members);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }

    vis
}

fn skip_ws(tokens: &[sass_parser::syntax::SyntaxToken], start: usize) -> usize {
    let mut i = start;
    while i < tokens.len() && tokens[i].kind() == SyntaxKind::WHITESPACE {
        i += 1;
    }
    i
}

fn parse_member_list(tokens: &[sass_parser::syntax::SyntaxToken], start: usize) -> Vec<String> {
    let mut members = Vec::new();
    let mut i = start;
    while i < tokens.len() {
        let kind = tokens[i].kind();
        if kind == SyntaxKind::WHITESPACE || kind == SyntaxKind::COMMA {
            i += 1;
            continue;
        }
        if kind == SyntaxKind::SEMICOLON {
            break;
        }
        if kind == SyntaxKind::IDENT {
            let text = tokens[i].text();
            if text == "as" || text == "with" {
                break;
            }
            members.push(text.to_string());
        } else if kind == SyntaxKind::DOLLAR {
            // Variable: $name — take the next IDENT
            i += 1;
            if i < tokens.len() && tokens[i].kind() == SyntaxKind::IDENT {
                members.push(tokens[i].text().to_string());
            }
        } else {
            break;
        }
        i += 1;
    }
    members
}

/// Walk all `FORWARD_RULE` nodes in a file's CST and find token ranges where
/// `name` appears in a `show` or `hide` clause. For variables, matches `$name`.
fn find_name_in_forward_clauses(
    root: &SyntaxNode,
    name: &str,
    kind: symbols::SymbolKind,
) -> Vec<TextRange> {
    let mut results = Vec::new();

    for node in root.descendants() {
        if node.kind() != SyntaxKind::FORWARD_RULE {
            continue;
        }

        let tokens: Vec<_> = node
            .children_with_tokens()
            .filter_map(NodeOrToken::into_token)
            .collect();

        let mut i = 0;
        let mut in_show_hide = false;

        while i < tokens.len() {
            let tok = &tokens[i];
            if tok.kind() == SyntaxKind::IDENT && (tok.text() == "show" || tok.text() == "hide") {
                in_show_hide = true;
                i += 1;
                continue;
            }

            if !in_show_hide {
                i += 1;
                continue;
            }

            // End of show/hide list
            if tok.kind() == SyntaxKind::SEMICOLON {
                break;
            }
            if tok.kind() == SyntaxKind::IDENT && (tok.text() == "as" || tok.text() == "with") {
                break;
            }

            // Variable: $name
            if kind == symbols::SymbolKind::Variable
                && tok.kind() == SyntaxKind::DOLLAR
                && let Some(next) = tokens.get(i + 1)
                && next.kind() == SyntaxKind::IDENT
                && next.text() == name
            {
                results.push(next.text_range());
                i += 2;
                continue;
            }

            // Function/mixin/placeholder: plain IDENT
            if kind != symbols::SymbolKind::Variable
                && tok.kind() == SyntaxKind::IDENT
                && tok.text() == name
            {
                results.push(tok.text_range());
            }

            i += 1;
        }
    }

    results
}

/// A `package.json`'s stylesheet entries (`None` if it does not parse), and the
/// modification time and length of the file they were read from.
struct CachedManifest {
    stamp: (Option<std::time::SystemTime>, u64),
    entries: Option<Arc<[String]>>,
}

#[derive(Debug, PartialEq, Eq)]
enum PackageLookup {
    /// The stylesheet the package's manifest names.
    Entry(PathBuf),
    /// The package is installed, but the server cannot tell what loads from it.
    Installed,
    Absent,
}

/// Split a bare package URL into its package name and the rest of the path.
fn package_name(url: &str) -> Option<(&str, &str)> {
    if url.is_empty() || url.starts_with(['.', '/', '\\']) {
        return None;
    }
    let segments = if url.starts_with('@') { 2 } else { 1 };
    let end = url
        .match_indices('/')
        .nth(segments - 1)
        .map_or(url.len(), |(i, _)| i);
    let (name, rest) = url.split_at(end);
    if segments == 2 && !name.contains('/') {
        return None;
    }
    Some((name, rest.trim_start_matches('/')))
}

/// Whether `url` is one the resolver looks up on disk: not a URL with a scheme, as
/// `pkg:` or `https:`, which only a custom importer loads, nor a bundler's `~` prefix.
fn is_resolvable_url(url: &str) -> bool {
    if url.starts_with('~') {
        return false;
    }
    let scheme_len = url
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
        .unwrap_or(url.len());
    let has_scheme = scheme_len > 0
        && url.starts_with(|c: char| c.is_ascii_alphabetic())
        && url[scheme_len..].starts_with(':');
    !has_scheme
}

fn is_scss_sass_or_css(name: &str) -> bool {
    Path::new(name).extension().is_some_and(|ext| {
        ext.eq_ignore_ascii_case("scss")
            || ext.eq_ignore_ascii_case("sass")
            || ext.eq_ignore_ascii_case("css")
    })
}

fn is_visible(vis: &ForwardVisibility, name: &str) -> bool {
    if let Some(show) = &vis.show {
        return show.iter().any(|s| s == name);
    }
    if let Some(hide) = &vis.hide {
        return !hide.iter().any(|s| s == name);
    }
    true
}

// ── URI ↔ Path conversion ───────────────────────────────────────────

pub(crate) fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    uri.to_file_path().map(std::borrow::Cow::into_owned)
}

pub(crate) fn path_to_uri(path: &Path) -> Uri {
    Uri::from_file_path(path).unwrap_or_else(|| {
        // Percent-encode the path for URI safety (spaces, #, %, etc.)
        let path_str = path.to_string_lossy();
        let encoded: String = path_str
            .bytes()
            .flat_map(|b| match b {
                b'/' | b'.' | b'-' | b'_' | b'~' | b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => {
                    vec![b as char]
                }
                _ => format!("%{b:02X}").chars().collect(),
            })
            .collect();
        let encoded = encoded.strip_prefix('/').unwrap_or(&encoded);
        let s = format!("file:///{encoded}");
        match s.parse() {
            Ok(uri) => uri,
            Err(e) => {
                tracing::error!(?path, %e, "failed to construct URI from path");
                // Last-resort: return a syntactically valid but unresolvable URI
                "file:///invalid-path".parse().unwrap()
            }
        }
    })
}

// ── Helpers for external callers ────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_namespace_simple() {
        assert_eq!(
            default_namespace("colors"),
            Namespace::Named("colors".into())
        );
    }

    #[test]
    fn default_namespace_with_path() {
        assert_eq!(
            default_namespace("src/utils/colors"),
            Namespace::Named("colors".into())
        );
    }

    #[test]
    fn default_namespace_builtin() {
        assert_eq!(
            default_namespace("sass:math"),
            Namespace::Named("math".into())
        );
    }

    #[test]
    fn default_namespace_partial() {
        assert_eq!(
            default_namespace("_mixins"),
            Namespace::Named("mixins".into())
        );
    }

    #[test]
    fn default_namespace_sass_extension() {
        assert_eq!(
            default_namespace("base.sass"),
            Namespace::Named("base".into())
        );
    }

    #[test]
    fn default_namespace_css_extension() {
        assert_eq!(
            default_namespace("vendor.css"),
            Namespace::Named("vendor".into())
        );
    }

    #[test]
    fn extract_namespace_as_alias() {
        let (green, _) = sass_parser::parse_scss("@use \"colors\" as c;");
        let root = SyntaxNode::new_root(green);
        let imports = imports::collect_imports(&root);
        assert_eq!(imports.len(), 1);
        let ns = extract_namespace(&root, &imports[0]);
        assert_eq!(ns, Namespace::Named("c".into()));
    }

    #[test]
    fn extract_namespace_as_star() {
        let (green, _) = sass_parser::parse_scss("@use \"colors\" as *;");
        let root = SyntaxNode::new_root(green);
        let imports = imports::collect_imports(&root);
        let ns = extract_namespace(&root, &imports[0]);
        assert_eq!(ns, Namespace::Star);
    }

    #[test]
    fn extract_namespace_default() {
        let (green, _) = sass_parser::parse_scss("@use \"sass:math\";");
        let root = SyntaxNode::new_root(green);
        let imports = imports::collect_imports(&root);
        let ns = extract_namespace(&root, &imports[0]);
        assert_eq!(ns, Namespace::Named("math".into()));
    }

    #[test]
    fn extract_namespace_default_path() {
        let (green, _) = sass_parser::parse_scss("@use \"src/utils\";");
        let root = SyntaxNode::new_root(green);
        let imports = imports::collect_imports(&root);
        let ns = extract_namespace(&root, &imports[0]);
        assert_eq!(ns, Namespace::Named("utils".into()));
    }

    fn make_info(source: &str) -> ModuleInfo {
        let (green, _) = sass_parser::parse_scss(source);
        let root = SyntaxNode::new_root(green.clone());
        let syms = symbols::collect_symbols(&root);
        let li = sass_parser::line_index::LineIndex::new(source);
        ModuleInfo {
            syntax: Syntax::Scss,
            symbols: Arc::new(syms),
            green: Some(green),
            line_index: li,
            source_text: Some(source.to_owned()),
            has_legacy_import: false,
            has_unresolved_use: false,
            generation: 0,
            missing_imports: Vec::new(),
        }
    }

    #[test]
    fn module_graph_local_resolution() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let uri: Uri = "file:///test.scss".parse().unwrap();
        graph
            .files
            .insert(uri.clone(), make_info("$color: red;\n@mixin btn { }"));

        let result = graph.resolve_unqualified(&uri, "color", symbols::SymbolKind::Variable);
        assert!(result.is_some());
        let (found_uri, sym) = result.unwrap();
        assert_eq!(found_uri, uri);
        assert_eq!(sym.name, "color");

        let result = graph.resolve_unqualified(&uri, "btn", symbols::SymbolKind::Mixin);
        assert!(result.is_some());
    }

    #[test]
    fn module_graph_visible_symbols() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let uri: Uri = "file:///main.scss".parse().unwrap();
        let dep_uri: Uri = "file:///colors.scss".parse().unwrap();

        // Index dependency
        graph
            .files
            .insert(dep_uri.clone(), make_info("$primary: blue;"));

        // Index main with manual edge
        graph.files.insert(uri.clone(), make_info("$local: red;"));
        graph.edges.insert(
            uri.clone(),
            vec![ImportEdge {
                target: dep_uri.clone(),
                namespace: Namespace::Named("colors".into()),
                kind: ImportKind::Use,
                visibility: ForwardVisibility::default(),
            }],
        );

        let visible = graph.visible_symbols(&uri);
        // local: $local (no prefix), imported: $primary (prefix "colors")
        assert_eq!(visible.len(), 2);
        let local = visible.iter().find(|(p, _, _)| p.is_none()).unwrap();
        assert_eq!(local.2.name, "local");
        let imported = visible.iter().find(|(p, _, _)| p.is_some()).unwrap();
        assert_eq!(imported.0.as_deref(), Some("colors"));
        assert_eq!(imported.2.name, "primary");
    }

    #[test]
    fn qualified_resolution() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let uri: Uri = "file:///main.scss".parse().unwrap();
        let dep_uri: Uri = "file:///colors.scss".parse().unwrap();

        graph.files.insert(
            dep_uri.clone(),
            make_info("$primary: blue;\n$secondary: green;"),
        );

        graph.files.insert(uri.clone(), make_info(""));
        graph.edges.insert(
            uri.clone(),
            vec![ImportEdge {
                target: dep_uri,
                namespace: Namespace::Named("c".into()),
                kind: ImportKind::Use,
                visibility: ForwardVisibility::default(),
            }],
        );

        // c.$primary → should resolve
        let result = graph.resolve_qualified(&uri, "c", "primary", symbols::SymbolKind::Variable);
        assert!(result.is_some());
        assert_eq!(result.unwrap().1.name, "primary");

        // c.$nonexistent → None
        let result =
            graph.resolve_qualified(&uri, "c", "nonexistent", symbols::SymbolKind::Variable);
        assert!(result.is_none());

        // wrong namespace
        let result =
            graph.resolve_qualified(&uri, "colors", "primary", symbols::SymbolKind::Variable);
        assert!(result.is_none());
    }

    // ── @forward visibility tests ───────────────────────────────────

    /// 3-file chain: consumer @use "mid" as * → mid @forward "lib" with vis → lib defines symbols
    fn setup_forward_chain(vis: ForwardVisibility) -> (ModuleGraph, Uri, Uri, Uri) {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let consumer_uri: Uri = "file:///consumer.scss".parse().unwrap();
        let mid_uri: Uri = "file:///mid.scss".parse().unwrap();
        let lib_uri: Uri = "file:///lib.scss".parse().unwrap();

        graph.files.insert(
            lib_uri.clone(),
            make_info("$primary: blue;\n$secondary: green;\n@mixin btn { }\n@function size() { @return 1; }"),
        );

        graph.files.insert(mid_uri.clone(), make_info(""));
        // mid @forward "lib" with visibility
        graph.edges.insert(
            mid_uri.clone(),
            vec![ImportEdge {
                target: lib_uri.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Forward,
                visibility: vis,
            }],
        );

        graph.files.insert(consumer_uri.clone(), make_info(""));
        // consumer @use "mid" as *
        graph.edges.insert(
            consumer_uri.clone(),
            vec![ImportEdge {
                target: mid_uri.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Use,
                visibility: ForwardVisibility::default(),
            }],
        );

        (graph, consumer_uri, mid_uri, lib_uri)
    }

    #[test]
    fn forward_show_filter() {
        let vis = ForwardVisibility {
            show: Some(vec!["primary".into()]),
            ..Default::default()
        };
        let (graph, consumer, _, _) = setup_forward_chain(vis);

        // $primary is in show list → visible
        let r = graph.resolve_unqualified(&consumer, "primary", symbols::SymbolKind::Variable);
        assert!(r.is_some());

        // $secondary is NOT in show list → hidden
        let r = graph.resolve_unqualified(&consumer, "secondary", symbols::SymbolKind::Variable);
        assert!(r.is_none());

        // btn mixin is NOT in show list → hidden
        let r = graph.resolve_unqualified(&consumer, "btn", symbols::SymbolKind::Mixin);
        assert!(r.is_none());
    }

    #[test]
    fn forward_hide_filter() {
        let vis = ForwardVisibility {
            hide: Some(vec!["secondary".into(), "btn".into()]),
            ..Default::default()
        };
        let (graph, consumer, _, _) = setup_forward_chain(vis);

        // $primary not hidden → visible
        let r = graph.resolve_unqualified(&consumer, "primary", symbols::SymbolKind::Variable);
        assert!(r.is_some());

        // $secondary hidden → not visible
        let r = graph.resolve_unqualified(&consumer, "secondary", symbols::SymbolKind::Variable);
        assert!(r.is_none());

        // btn hidden → not visible
        let r = graph.resolve_unqualified(&consumer, "btn", symbols::SymbolKind::Mixin);
        assert!(r.is_none());

        // size not hidden → visible
        let r = graph.resolve_unqualified(&consumer, "size", symbols::SymbolKind::Function);
        assert!(r.is_some());
    }

    #[test]
    fn forward_prefix_rename() {
        let vis = ForwardVisibility {
            prefix: Some("lib-".into()),
            ..Default::default()
        };
        let (graph, consumer, _, _) = setup_forward_chain(vis);

        // visible_symbols from consumer: symbols get prefix lib-*
        let visible = graph.visible_symbols(&consumer);
        let names: Vec<&str> = visible.iter().map(|(_, _, s)| s.name.as_str()).collect();
        assert!(names.contains(&"lib-primary"));
        assert!(names.contains(&"lib-secondary"));
        assert!(names.contains(&"lib-btn"));
        assert!(names.contains(&"lib-size"));
        assert!(!names.contains(&"primary"));
    }

    #[test]
    fn forward_prefix_resolution() {
        let vis = ForwardVisibility {
            prefix: Some("lib-".into()),
            ..Default::default()
        };
        let (graph, consumer, _, _) = setup_forward_chain(vis);

        // resolve_unqualified("lib-primary") → strips prefix → finds "primary"
        let r = graph.resolve_unqualified(&consumer, "lib-primary", symbols::SymbolKind::Variable);
        assert!(r.is_some());
        assert_eq!(r.unwrap().1.name, "primary");

        // "primary" without prefix → not found (prefix required)
        let r = graph.resolve_unqualified(&consumer, "primary", symbols::SymbolKind::Variable);
        assert!(r.is_none());
    }

    #[test]
    fn forward_combined_prefix_hide() {
        let vis = ForwardVisibility {
            prefix: Some("lib-".into()),
            hide: Some(vec!["secondary".into()]),
            ..Default::default()
        };
        let (graph, consumer, _, _) = setup_forward_chain(vis);

        // lib-primary → strips prefix → "primary" not hidden → found
        let r = graph.resolve_unqualified(&consumer, "lib-primary", symbols::SymbolKind::Variable);
        assert!(r.is_some());

        // lib-secondary → strips prefix → "secondary" is hidden → not found
        let r =
            graph.resolve_unqualified(&consumer, "lib-secondary", symbols::SymbolKind::Variable);
        assert!(r.is_none());

        // visible_symbols should have lib-primary, lib-btn, lib-size but NOT lib-secondary
        let visible = graph.visible_symbols(&consumer);
        let names: Vec<&str> = visible.iter().map(|(_, _, s)| s.name.as_str()).collect();
        assert!(names.contains(&"lib-primary"));
        assert!(!names.contains(&"lib-secondary"));
        assert!(names.contains(&"lib-btn"));
    }

    #[test]
    fn nested_forward_visibility() {
        // lib defines $primary, $secondary, @mixin btn
        // mid @forward "lib" show primary, btn
        // top @forward "mid" as m-*
        // consumer @use "top" as *
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let consumer_uri: Uri = "file:///consumer.scss".parse().unwrap();
        let top_uri: Uri = "file:///top.scss".parse().unwrap();
        let mid_uri: Uri = "file:///mid.scss".parse().unwrap();
        let lib_uri: Uri = "file:///lib.scss".parse().unwrap();

        graph.files.insert(
            lib_uri.clone(),
            make_info("$primary: blue;\n$secondary: green;\n@mixin btn { }"),
        );

        graph.files.insert(mid_uri.clone(), make_info(""));
        graph.edges.insert(
            mid_uri.clone(),
            vec![ImportEdge {
                target: lib_uri.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Forward,
                visibility: ForwardVisibility {
                    show: Some(vec!["primary".into(), "btn".into()]),
                    ..Default::default()
                },
            }],
        );

        graph.files.insert(top_uri.clone(), make_info(""));
        graph.edges.insert(
            top_uri.clone(),
            vec![ImportEdge {
                target: mid_uri.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Forward,
                visibility: ForwardVisibility {
                    prefix: Some("m-".into()),
                    ..Default::default()
                },
            }],
        );

        graph.files.insert(consumer_uri.clone(), make_info(""));
        graph.edges.insert(
            consumer_uri.clone(),
            vec![ImportEdge {
                target: top_uri.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Use,
                visibility: ForwardVisibility::default(),
            }],
        );

        // m-primary visible (prefix m- + show includes primary)
        let r =
            graph.resolve_unqualified(&consumer_uri, "m-primary", symbols::SymbolKind::Variable);
        assert!(r.is_some());

        // m-btn visible
        let r = graph.resolve_unqualified(&consumer_uri, "m-btn", symbols::SymbolKind::Mixin);
        assert!(r.is_some());

        // m-secondary filtered out by inner show list
        let r =
            graph.resolve_unqualified(&consumer_uri, "m-secondary", symbols::SymbolKind::Variable);
        assert!(r.is_none());

        // primary without prefix → not found
        let r = graph.resolve_unqualified(&consumer_uri, "primary", symbols::SymbolKind::Variable);
        assert!(r.is_none());
    }

    #[test]
    fn forward_as_does_not_create_namespace() {
        // @forward "lib" as btn-* should NOT create Named("btn-") namespace
        let (green, _) = sass_parser::parse_scss("@forward \"lib\" as btn-*;");
        let root = SyntaxNode::new_root(green);
        let imports = imports::collect_imports(&root);
        assert_eq!(imports.len(), 1);
        let ns = extract_namespace(&root, &imports[0]);
        assert_eq!(ns, Namespace::Star);
    }

    // ── Builtin module tests ────────────────────────────────────────

    fn setup_builtin_graph(module: &str, namespace: Namespace) -> (ModuleGraph, Uri) {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let uri: Uri = "file:///main.scss".parse().unwrap();

        graph.files.insert(uri.clone(), make_info(""));

        let syms = builtins::builtin_symbols(module).unwrap();
        graph.builtin_symbols.insert(module.to_owned(), syms);

        let target_uri: Uri = builtins::builtin_uri(module).parse().unwrap();
        graph.edges.insert(
            uri.clone(),
            vec![ImportEdge {
                target: target_uri,
                namespace,
                kind: ImportKind::Use,
                visibility: ForwardVisibility::default(),
            }],
        );

        (graph, uri)
    }

    #[test]
    fn builtin_qualified_resolution() {
        let (graph, uri) = setup_builtin_graph("math", Namespace::Named("math".into()));

        let r = graph.resolve_qualified(&uri, "math", "ceil", symbols::SymbolKind::Function);
        assert!(r.is_some());
        let (target_uri, sym) = r.unwrap();
        assert_eq!(sym.name, "ceil");
        assert!(builtins::is_builtin_uri(target_uri.as_str()));
    }

    #[test]
    fn builtin_alias_resolution() {
        let (graph, uri) = setup_builtin_graph("math", Namespace::Named("m".into()));

        let r = graph.resolve_qualified(&uri, "m", "ceil", symbols::SymbolKind::Function);
        assert!(r.is_some());
        assert_eq!(r.unwrap().1.name, "ceil");

        // Wrong namespace
        let r = graph.resolve_qualified(&uri, "math", "ceil", symbols::SymbolKind::Function);
        assert!(r.is_none());
    }

    #[test]
    fn builtin_star_import() {
        let (graph, uri) = setup_builtin_graph("math", Namespace::Star);

        let r = graph.resolve_unqualified(&uri, "ceil", symbols::SymbolKind::Function);
        assert!(r.is_some());
        assert_eq!(r.unwrap().1.name, "ceil");

        let r = graph.resolve_unqualified(&uri, "pi", symbols::SymbolKind::Variable);
        assert!(r.is_some());
    }

    #[test]
    fn builtin_visible_symbols() {
        let (graph, uri) = setup_builtin_graph("math", Namespace::Named("math".into()));

        let visible = graph.visible_symbols(&uri);
        let math_syms: Vec<&str> = visible
            .iter()
            .filter(|(ns, _, _)| ns.as_deref() == Some("math"))
            .map(|(_, _, s)| s.name.as_str())
            .collect();
        assert!(math_syms.contains(&"ceil"));
        assert!(math_syms.contains(&"pi"));
        assert!(math_syms.contains(&"floor"));
        assert!(math_syms.len() > 20);
    }

    #[test]
    fn builtin_has_docs() {
        let (graph, uri) = setup_builtin_graph("color", Namespace::Named("color".into()));

        let r = graph.resolve_qualified(&uri, "color", "mix", symbols::SymbolKind::Function);
        assert!(r.is_some());
        let sym = r.unwrap().1;
        assert!(sym.doc.is_some());
        assert!(sym.params.is_some());
    }

    #[test]
    fn builtin_unknown_module() {
        let syms = builtins::builtin_symbols("nope");
        assert!(syms.is_none());
    }

    // ── Prepend imports tests ───────────────────────────────────────

    #[test]
    fn prepend_import_visible_symbols() {
        // Simulate: prependImports = ["globals"] → every file gets @use "globals" as *
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let uri: Uri = "file:///main.scss".parse().unwrap();
        let globals_uri: Uri = "file:///globals.scss".parse().unwrap();

        graph.files.insert(
            globals_uri.clone(),
            make_info("$brand: red;\n@mixin container { }"),
        );

        graph.files.insert(uri.clone(), make_info("$local: blue;"));

        // Synthetic star import from prepend
        graph.edges.insert(
            uri.clone(),
            vec![ImportEdge {
                target: globals_uri.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Use,
                visibility: ForwardVisibility::default(),
            }],
        );

        let visible = graph.visible_symbols(&uri);
        let names: Vec<&str> = visible.iter().map(|(_, _, s)| s.name.as_str()).collect();
        assert!(names.contains(&"local"));
        assert!(names.contains(&"brand"));
        assert!(names.contains(&"container"));
    }

    #[test]
    fn prepend_import_unqualified_resolution() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let uri: Uri = "file:///main.scss".parse().unwrap();
        let globals_uri: Uri = "file:///globals.scss".parse().unwrap();

        graph
            .files
            .insert(globals_uri.clone(), make_info("$brand: red;"));

        graph.files.insert(uri.clone(), make_info(""));

        graph.edges.insert(
            uri.clone(),
            vec![ImportEdge {
                target: globals_uri.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Use,
                visibility: ForwardVisibility::default(),
            }],
        );

        let r = graph.resolve_unqualified(&uri, "brand", symbols::SymbolKind::Variable);
        assert!(r.is_some());
        assert_eq!(r.unwrap().1.name, "brand");
    }

    #[test]
    fn config_deserializes_prepend_imports() {
        let json = serde_json::json!({
            "loadPaths": ["src/styles"],
            "prependImports": ["src/globals", "src/vars"],
            "importAliases": {}
        });
        let config: crate::config::SassAnalyzerConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.prepend_imports, vec!["src/globals", "src/vars"]);
    }

    // ── Rename safety tests ─────────────────────────────────────────

    #[test]
    fn check_name_conflict_same_kind() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let uri: Uri = "file:///test.scss".parse().unwrap();
        graph
            .files
            .insert(uri.clone(), make_info("$color: red;\n$primary: blue;"));

        assert!(graph.check_name_conflict(&uri, "primary", symbols::SymbolKind::Variable));
        assert!(!graph.check_name_conflict(&uri, "shade", symbols::SymbolKind::Variable));
    }

    #[test]
    fn check_name_conflict_different_kind_no_conflict() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let uri: Uri = "file:///test.scss".parse().unwrap();
        graph.files.insert(
            uri.clone(),
            make_info("$color: red;\n@function color() { @return red; }"),
        );

        // "color" exists as function, but we're checking for variable → no conflict
        assert!(!graph.check_name_conflict(&uri, "color", symbols::SymbolKind::Mixin));
    }

    #[test]
    fn find_forward_show_hide_variable() {
        let source = "@forward \"lib\" show $primary, $secondary;";
        let (green, _) = sass_parser::parse_scss(source);
        let root = SyntaxNode::new_root(green);

        let ranges = find_name_in_forward_clauses(&root, "primary", symbols::SymbolKind::Variable);
        assert_eq!(ranges.len(), 1);
        let text = &source[usize::from(ranges[0].start())..usize::from(ranges[0].end())];
        assert_eq!(text, "primary");
    }

    #[test]
    fn find_forward_show_hide_mixin() {
        let source = "@forward \"lib\" show btn, card;";
        let (green, _) = sass_parser::parse_scss(source);
        let root = SyntaxNode::new_root(green);

        let ranges = find_name_in_forward_clauses(&root, "btn", symbols::SymbolKind::Mixin);
        assert_eq!(ranges.len(), 1);
        let text = &source[usize::from(ranges[0].start())..usize::from(ranges[0].end())];
        assert_eq!(text, "btn");
    }

    #[test]
    fn find_forward_hide_clause() {
        let source = "@forward \"lib\" hide $internal;";
        let (green, _) = sass_parser::parse_scss(source);
        let root = SyntaxNode::new_root(green);

        let ranges = find_name_in_forward_clauses(&root, "internal", symbols::SymbolKind::Variable);
        assert_eq!(ranges.len(), 1);
    }

    #[test]
    fn find_forward_clause_no_match() {
        let source = "@forward \"lib\" show $primary;";
        let (green, _) = sass_parser::parse_scss(source);
        let root = SyntaxNode::new_root(green);

        let ranges =
            find_name_in_forward_clauses(&root, "secondary", symbols::SymbolKind::Variable);
        assert!(ranges.is_empty());
    }

    #[test]
    fn forward_reaches_direct() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let a: Uri = "file:///a.scss".parse().unwrap();
        let b: Uri = "file:///b.scss".parse().unwrap();

        graph.edges.insert(
            a.clone(),
            vec![ImportEdge {
                target: b.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Forward,
                visibility: ForwardVisibility::default(),
            }],
        );

        assert!(graph.forward_reaches(&b, &b));
        assert!(graph.forward_reaches(&a, &b));
        assert!(!graph.forward_reaches(&b, &a));
    }

    #[test]
    fn find_forward_show_hide_refs_integration() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let main_uri: Uri = "file:///main.scss".parse().unwrap();
        let lib_uri: Uri = "file:///lib.scss".parse().unwrap();

        graph
            .files
            .insert(lib_uri.clone(), make_info("$primary: blue;"));

        // main: @forward "lib" show $primary;
        let main_source = "@forward \"lib\" show $primary;";
        graph.files.insert(main_uri.clone(), make_info(main_source));
        graph.edges.insert(
            main_uri.clone(),
            vec![ImportEdge {
                target: lib_uri.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Forward,
                visibility: ForwardVisibility {
                    show: Some(vec!["primary".into()]),
                    ..Default::default()
                },
            }],
        );

        let refs = graph.find_forward_show_hide_references(
            &lib_uri,
            "primary",
            symbols::SymbolKind::Variable,
        );
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].0, main_uri);
        let text = &main_source[usize::from(refs[0].1.start())..usize::from(refs[0].1.end())];
        assert_eq!(text, "primary");
    }

    #[test]
    fn path_traversal_blocked_outside_roots() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        // Use a known directory as allowed root
        let tmp = std::env::temp_dir();
        graph.set_allowed_roots(vec![tmp.clone()]);

        // Path inside the root is allowed
        assert!(graph.is_path_allowed(&tmp.join("some_file.scss")));

        // Path outside the root is blocked
        assert!(!graph.is_path_allowed(Path::new("/etc/passwd")));
    }

    #[test]
    fn path_traversal_permissive_without_roots() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        // No roots configured → permissive fallback
        assert!(graph.is_path_allowed(Path::new("/any/path")));
    }

    #[test]
    fn path_traversal_dotdot_resolved() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let tmp = std::env::temp_dir();
        graph.set_allowed_roots(vec![tmp.clone()]);

        // A path that uses `..` to escape should be blocked
        let escaped = tmp.join("subdir").join("..").join("..").join("etc");
        assert!(!graph.is_path_allowed(&escaped));
    }

    // ── Circular import handling ──────────────────────────────────────

    #[test]
    fn circular_use_does_not_loop() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let a: Uri = "file:///a.scss".parse().unwrap();
        let b: Uri = "file:///b.scss".parse().unwrap();

        graph.files.insert(a.clone(), make_info("$from_a: red;"));
        graph.files.insert(b.clone(), make_info("$from_b: blue;"));

        // a → b (star import)
        graph.edges.insert(
            a.clone(),
            vec![ImportEdge {
                target: b.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Use,
                visibility: ForwardVisibility::default(),
            }],
        );
        // b → a (star import — circular)
        graph.edges.insert(
            b.clone(),
            vec![ImportEdge {
                target: a.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Use,
                visibility: ForwardVisibility::default(),
            }],
        );

        // Should terminate, not infinite loop
        let r = graph.resolve_unqualified(&a, "from_b", symbols::SymbolKind::Variable);
        assert!(r.is_some());
        assert_eq!(r.unwrap().1.name, "from_b");

        let r = graph.resolve_unqualified(&b, "from_a", symbols::SymbolKind::Variable);
        assert!(r.is_some());
        assert_eq!(r.unwrap().1.name, "from_a");
    }

    #[test]
    fn circular_forward_does_not_loop() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let a: Uri = "file:///a.scss".parse().unwrap();
        let b: Uri = "file:///b.scss".parse().unwrap();
        let c: Uri = "file:///c.scss".parse().unwrap();

        graph.files.insert(a.clone(), make_info("$a_var: 1;"));
        graph.files.insert(b.clone(), make_info(""));
        graph.files.insert(c.clone(), make_info("$c_var: 3;"));

        // a → b (forward), b → c (forward), c → a (forward — cycle)
        graph.edges.insert(
            a.clone(),
            vec![ImportEdge {
                target: b.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Forward,
                visibility: ForwardVisibility::default(),
            }],
        );
        graph.edges.insert(
            b.clone(),
            vec![ImportEdge {
                target: c.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Forward,
                visibility: ForwardVisibility::default(),
            }],
        );
        graph.edges.insert(
            c.clone(),
            vec![ImportEdge {
                target: a.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Forward,
                visibility: ForwardVisibility::default(),
            }],
        );

        // Consumer uses a as *
        let consumer: Uri = "file:///consumer.scss".parse().unwrap();
        graph.files.insert(consumer.clone(), make_info(""));
        graph.edges.insert(
            consumer.clone(),
            vec![ImportEdge {
                target: a.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Use,
                visibility: ForwardVisibility::default(),
            }],
        );

        // Should resolve through forward chain without infinite loop
        let r = graph.resolve_unqualified(&consumer, "c_var", symbols::SymbolKind::Variable);
        assert!(r.is_some());
        assert_eq!(r.unwrap().1.name, "c_var");

        // visible_symbols should also terminate
        let visible = graph.visible_symbols(&consumer);
        let names: Vec<&str> = visible.iter().map(|(_, _, s)| s.name.as_str()).collect();
        assert!(names.contains(&"a_var"));
        assert!(names.contains(&"c_var"));
    }

    #[test]
    fn self_import_does_not_loop() {
        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let a: Uri = "file:///a.scss".parse().unwrap();

        graph.files.insert(a.clone(), make_info("$x: 1;"));

        // a imports itself
        graph.edges.insert(
            a.clone(),
            vec![ImportEdge {
                target: a.clone(),
                namespace: Namespace::Star,
                kind: ImportKind::Use,
                visibility: ForwardVisibility::default(),
            }],
        );

        let r = graph.resolve_unqualified(&a, "x", symbols::SymbolKind::Variable);
        assert!(r.is_some());
    }

    #[test]
    fn evicted_sass_file_reparses_with_the_sass_parser() {
        let config = std::sync::Arc::new(crate::config::RuntimeConfig::default());
        config.apply(&crate::config::SassAnalyzerConfig {
            max_cached_trees: Some(1),
            ..Default::default()
        });
        let graph = ModuleGraph::new(std::sync::Arc::clone(&config));

        let source = ".btn\n  color: red\n";
        let (green, _) = sass_parser::parse_sass(source);
        let line_index = sass_parser::line_index::LineIndex::new(source);
        let symbols = {
            let root = SyntaxNode::new_root(green.clone());
            std::sync::Arc::new(symbols::collect_symbols(&root))
        };
        let uri: Uri = "file:///a.sass".parse().unwrap();
        graph.index_file(
            &uri,
            Syntax::Sass,
            green,
            symbols,
            line_index,
            source.to_owned(),
        );

        // Index a second file so the first one's green tree is evicted.
        let other = "$x: 1;\n";
        let (other_green, _) = sass_parser::parse_scss(other);
        let other_index = sass_parser::line_index::LineIndex::new(other);
        let other_symbols = {
            let root = SyntaxNode::new_root(other_green.clone());
            std::sync::Arc::new(symbols::collect_symbols(&root))
        };
        let other_uri: Uri = "file:///b.scss".parse().unwrap();
        graph.index_file(
            &other_uri,
            Syntax::Scss,
            other_green,
            other_symbols,
            other_index,
            other.to_owned(),
        );

        let green = graph.get_green(&uri).expect("green tree");
        let root = SyntaxNode::new_root(green);
        assert_eq!(root.text().to_string(), source, "lossless round-trip");
        assert!(
            root.descendants()
                .any(|n| n.kind() == SyntaxKind::DECLARATION),
            "indented Sass re-parsed as SCSS produces no DECLARATION; tree was:\n{root:#?}"
        );
    }

    fn index_scss(graph: &ModuleGraph, uri: &Uri, source: &str) {
        let (green, _) = sass_parser::parse_scss(source);
        let line_index = sass_parser::line_index::LineIndex::new(source);
        let symbols = {
            let root = SyntaxNode::new_root(green.clone());
            std::sync::Arc::new(symbols::collect_symbols(&root))
        };
        graph.index_file(
            uri,
            Syntax::Scss,
            green,
            symbols,
            line_index,
            source.to_owned(),
        );
    }

    fn graph_caching_one_tree() -> ModuleGraph {
        let config = std::sync::Arc::new(crate::config::RuntimeConfig::default());
        config.apply(&crate::config::SassAnalyzerConfig {
            max_cached_trees: Some(1),
            ..Default::default()
        });
        ModuleGraph::new(config)
    }

    #[test]
    fn reparse_of_replaced_source_is_not_cached() {
        let graph = graph_caching_one_tree();
        let uri: Uri = "file:///a.scss".parse().unwrap();
        let other: Uri = "file:///b.scss".parse().unwrap();
        index_scss(&graph, &uri, "$old: 1;\n");
        index_scss(&graph, &other, "$x: 1;\n");

        // A reader finds the tree evicted and re-parses the old source with no
        // guard held; meanwhile the worker indexes a new version, whose tree is
        // then evicted in turn.
        let Some(CachedGreen::Evicted {
            generation, source, ..
        }) = graph.cached_green(&uri)
        else {
            panic!("tree should be evicted");
        };
        index_scss(&graph, &uri, "$new: 2;\n");
        index_scss(&graph, &other, "$x: 1;\n");
        let (stale, _) = sass_parser::parse_scss(&source);
        let returned = graph.store_reparsed(&uri, generation, stale);
        assert_eq!(
            SyntaxNode::new_root(returned).text().to_string(),
            "$old: 1;\n"
        );

        let green = graph.get_green(&uri).expect("green tree");
        assert_eq!(SyntaxNode::new_root(green).text().to_string(), "$new: 2;\n");
    }

    #[test]
    fn reparse_of_current_source_is_cached() {
        let graph = graph_caching_one_tree();
        let uri: Uri = "file:///a.scss".parse().unwrap();
        let other: Uri = "file:///b.scss".parse().unwrap();
        index_scss(&graph, &uri, "$a: 1;\n");
        index_scss(&graph, &other, "$x: 1;\n");

        let green = graph.get_green(&uri).expect("green tree");
        assert_eq!(SyntaxNode::new_root(green).text().to_string(), "$a: 1;\n");
        assert!(
            matches!(graph.cached_green(&uri), Some(CachedGreen::Tree(_))),
            "the re-parsed tree should be cached"
        );
    }

    #[test]
    fn resolvable_urls() {
        for url in ["colors", "../a/b", "@alias/x", "a/b:c", "_x.scss"] {
            assert!(is_resolvable_url(url), "{url}");
        }
        for url in [
            "pkg:x",
            "https://x/y",
            "file:///a",
            "~bootstrap/x",
            "a+b.c-d:e",
        ] {
            assert!(!is_resolvable_url(url), "{url}");
        }
    }

    #[test]
    #[ignore = "stress test for lock recursion; run manually with --ignored"]
    fn concurrent_set_resolver_and_index_does_not_deadlock() {
        use std::sync::Arc;

        const INDEXED: usize = 500;

        // `_other.scss` must exist on disk and actually resolve: `ModuleResolver::resolve`
        // stats the filesystem, so a `@use` of a file that isn't there returns `NotFound`
        // and `index_file` never reaches `index_dependency`, never recurses into itself,
        // and never re-takes `self.resolver.read()` on the same thread — the exact path
        // Steps 1-2 fix. `_other.scss` importing itself makes the *recursive* `index_file`
        // call resolve an import too, so it takes the resolver guard a second time before
        // `index_dependency`'s `self.files.contains_key` check (see `self_import_does_not_loop`)
        // stops the recursion.
        let dir =
            std::env::temp_dir().join(format!("sass-analyzer-lock-stress-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create stress test dir");
        std::fs::write(dir.join("_other.scss"), "@use \"other\";\n$other: 1;\n")
            .expect("write _other.scss");

        let config = Arc::new(crate::config::RuntimeConfig::default());
        let graph = Arc::new(ModuleGraph::new(config));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let writer = {
            let graph = Arc::clone(&graph);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    graph.set_resolver(ModuleResolver::new());
                }
            })
        };

        for i in 0..INDEXED {
            let src = "@use \"other\";\n$a: 1;\n";
            let (green, _) = sass_parser::parse_scss(src);
            let line_index = sass_parser::line_index::LineIndex::new(src);
            let syms = {
                let root = SyntaxNode::new_root(green.clone());
                Arc::new(symbols::collect_symbols(&root))
            };
            let uri = path_to_uri(&dir.join(format!("f{i}.scss")));
            graph.index_file(&uri, Syntax::Scss, green, syms, line_index, src.to_owned());
        }

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();

        // If the @use above never resolved, `_other.scss` would never have been pulled
        // in via `index_dependency`, and everything above would be exercising ordinary
        // reader/writer contention rather than the recursive-lock hazard. Guard against
        // that regressing back to a vacuous test.
        let indexed_count = graph.file_count();
        assert!(
            indexed_count > INDEXED,
            "expected _other.scss to be indexed as a dependency via index_dependency \
             (file_count = {indexed_count}, {INDEXED} files were indexed directly); \
             the @use \"other\" import must not have resolved"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Index `src` as `dir/main.scss`.
    fn index_main(graph: &ModuleGraph, dir: &Path, src: &str) -> Uri {
        let (green, _) = sass_parser::parse_scss(src);
        let syms = Arc::new(symbols::collect_symbols(&SyntaxNode::new_root(
            green.clone(),
        )));
        let uri = path_to_uri(&dir.join("main.scss"));
        let line_index = sass_parser::line_index::LineIndex::new(src);
        graph.index_file(&uri, Syntax::Scss, green, syms, line_index, src.to_owned());
        uri
    }

    /// A package's manifest is read once per import while it is unchanged, and again
    /// once it changes.
    #[test]
    fn package_manifest_is_read_once_until_it_changes() {
        let dir =
            std::env::temp_dir().join(format!("sass-analyzer-manifest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let package = dir.join("node_modules").join("pkg");
        std::fs::create_dir_all(&package).unwrap();
        let manifest = package.join("package.json");
        std::fs::write(&manifest, r#"{ "sass": "missing.scss" }"#).unwrap();
        let reads = |graph: &ModuleGraph| graph.manifest_reads.load(Ordering::Relaxed);

        let graph = ModuleGraph::new(Arc::new(RuntimeConfig::default()));
        let src = "@use \"pkg\";\n";
        let uri = index_main(&graph, &dir, src);
        assert_eq!(reads(&graph), 1);
        assert!(
            graph.missing_imports(&uri).is_empty(),
            "an installed package is not missing"
        );
        index_main(&graph, &dir, src);
        assert_eq!(reads(&graph), 1);

        std::fs::write(package.join("_entry.scss"), "$x: 1;\n").unwrap();
        std::fs::write(&manifest, r#"{ "sass": "entry" }"#).unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&manifest)
            .unwrap()
            .set_modified(later)
            .unwrap();
        index_main(&graph, &dir, src);
        assert_eq!(reads(&graph), 2);
        assert_eq!(
            graph.resolve_import(&uri, "pkg", ImportKind::Use),
            Some(path_to_uri(&package.join("_entry.scss")))
        );
        assert_eq!(reads(&graph), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

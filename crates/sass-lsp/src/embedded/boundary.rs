//! Where a host document's positions and a block's meet.
//!
//! A request on a host is rewritten to address the block under its position
//! before a feature handler sees it, and whatever the handler answers is rewritten
//! to address the host before it is sent. The handlers know nothing of hosts, and
//! a block key never leaves the process: an answer that names a block that is
//! gone is dropped rather than sent with its key.

use std::collections::HashMap;

use serde::Serialize;
use tower_lsp_server::ls_types::{
    CallHierarchyIncomingCall, CallHierarchyItem, CallHierarchyOutgoingCall,
    CallHierarchyPrepareParams, CodeAction, CodeActionParams, CompletionItem, CompletionParams,
    CompletionResponse, CompletionTextEdit, Diagnostic, DocumentChangeOperation, DocumentChanges,
    DocumentHighlight, DocumentHighlightParams, DocumentLink, GotoDefinitionParams,
    GotoDefinitionResponse, Hover, HoverParams, InlayHint, InlayHintLabel, InlayHintParams,
    Location, LocationLink, OneOf, Position, PrepareRenameResponse, Range, ReferenceParams,
    RenameParams, ResourceOp, SignatureHelpParams, SymbolInformation, TextDocumentEdit,
    TextDocumentIdentifier, TextDocumentPositionParams, TextEdit, Uri, WorkspaceEdit,
};

use super::host::{BlockSlot, HostIndex};
use super::key;
use super::origin::Origin;

/// A block and where it lies in its host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Route {
    pub host: Uri,
    pub key: Uri,
    pub origin: Origin,
    /// Where the block's text ends, in the host.
    pub end: Position,
}

impl Route {
    fn of(host: &Uri, slot: &BlockSlot) -> Self {
        Self {
            host: host.clone(),
            key: slot.key.clone(),
            origin: slot.origin,
            end: slot.end,
        }
    }

    fn start(&self) -> Position {
        self.origin.to_host(Position::new(0, 0))
    }

    /// Whether a host position is in the block. Its end counts: a cursor at the
    /// end of the text is still in it.
    fn contains(&self, pos: Position) -> bool {
        self.start() <= pos && pos <= self.end
    }

    fn to_local(&self, pos: Position) -> Option<Position> {
        self.contains(pos)
            .then(|| self.origin.to_local(pos))
            .flatten()
    }

    fn range_to_local(&self, range: Range) -> Option<Range> {
        (self.contains(range.start) && self.contains(range.end))
            .then(|| self.origin.range_to_local(range))?
    }

    /// The part of a host range that lies in the block, in the block's positions.
    fn clip_to_local(&self, range: Range) -> Option<Range> {
        let start = range.start.max(self.start());
        let end = range.end.min(self.end);
        (start <= end).then(|| self.range_to_local(Range::new(start, end)))?
    }

    /// A handler may place an edit past the last line of its document, which an
    /// editor reads as the document's end. Past a block's end lies the rest of the
    /// host, so such a position is brought back to the block's end here.
    fn to_host(&self, pos: Position) -> Position {
        self.origin.to_host(pos).min(self.end)
    }

    fn range_to_host(&self, range: Range) -> Range {
        let range = self.origin.range_to_host(range);
        Range::new(range.start.min(self.end), range.end.min(self.end))
    }
}

pub(crate) enum Routed {
    /// The document is no host: the request goes to its handler as it is.
    Plain,
    /// The document is a host and the position is in none of its Sass blocks.
    Outside,
    Block(Route),
}

pub(crate) fn route(hosts: &HostIndex, uri: &Uri, pos: Position) -> Routed {
    // No editor sends a block key; a client that does gets no block by it.
    if key::is_block_key(uri) {
        return Routed::Outside;
    }
    let Some(entry) = hosts.get(uri) else {
        return Routed::Plain;
    };
    entry
        .blocks
        .iter()
        .map(|slot| Route::of(uri, slot))
        .find(|route| route.contains(pos))
        .map_or(Routed::Outside, Routed::Block)
}

/// Every Sass block of a host, for a request on the whole document; `None` for a
/// document that is no host.
pub(crate) fn blocks(hosts: &HostIndex, uri: &Uri) -> Option<Vec<Route>> {
    if key::is_block_key(uri) {
        return Some(Vec::new());
    }
    let entry = hosts.get(uri)?;
    Some(
        entry
            .blocks
            .iter()
            .map(|slot| Route::of(uri, slot))
            .collect(),
    )
}

/// Whether `uri` is a host or names a block of one: a document whose structure
/// belongs to the host's own language server.
pub(crate) fn is_embedded(hosts: &HostIndex, uri: &Uri) -> bool {
    key::is_block_key(uri) || hosts.contains_key(uri)
}

// ── Ingress ─────────────────────────────────────────────────────────

/// The request addresses a host outside its Sass blocks, and has no answer.
#[derive(Debug)]
pub(crate) struct Outside;

/// The block a request was rewritten to address, or `None` when it addresses a
/// plain document and was left as it was.
pub(crate) type Entered = Result<Option<Route>, Outside>;

/// A request on one position of a document.
pub(crate) trait AtPosition {
    fn at(&mut self) -> &mut TextDocumentPositionParams;
}

impl AtPosition for TextDocumentPositionParams {
    fn at(&mut self) -> &mut TextDocumentPositionParams {
        self
    }
}

macro_rules! at_position {
    ($($params:ty => $field:ident,)*) => {$(
        impl AtPosition for $params {
            fn at(&mut self) -> &mut TextDocumentPositionParams {
                &mut self.$field
            }
        }
    )*};
}

#[rustfmt::skip]
at_position! {
    HoverParams                => text_document_position_params,
    GotoDefinitionParams       => text_document_position_params,
    SignatureHelpParams        => text_document_position_params,
    DocumentHighlightParams    => text_document_position_params,
    CallHierarchyPrepareParams => text_document_position_params,
    CompletionParams           => text_document_position,
    ReferenceParams            => text_document_position,
    RenameParams               => text_document_position,
}

pub(crate) fn enter<P: AtPosition>(hosts: &HostIndex, params: &mut P) -> Entered {
    let at = params.at();
    match route(hosts, &at.text_document.uri, at.position) {
        Routed::Plain => Ok(None),
        Routed::Outside => Err(Outside),
        Routed::Block(route) => {
            at.position = route.to_local(at.position).ok_or(Outside)?;
            at.text_document.uri = route.key.clone();
            Ok(Some(route))
        }
    }
}

/// The block is the one the range starts in; what of the range lies past the
/// block's end is cut off. The diagnostics of the context that are not the
/// block's are dropped.
pub(crate) fn enter_code_action(hosts: &HostIndex, params: &mut CodeActionParams) -> Entered {
    match route(hosts, &params.text_document.uri, params.range.start) {
        Routed::Plain => Ok(None),
        Routed::Outside => Err(Outside),
        Routed::Block(route) => {
            params.range = route.clip_to_local(params.range).ok_or(Outside)?;
            params.text_document.uri = route.key.clone();
            params.context.diagnostics = std::mem::take(&mut params.context.diagnostics)
                .into_iter()
                .filter_map(|mut diagnostic| {
                    diagnostic.range = route.range_to_local(diagnostic.range)?;
                    Some(diagnostic)
                })
                .collect();
            Ok(Some(route))
        }
    }
}

/// One request per block the range reaches into, each on the part of the range
/// in that block; `None` for a document that is no host.
pub(crate) fn enter_inlay_hints(
    hosts: &HostIndex,
    params: &InlayHintParams,
) -> Option<Vec<(Route, InlayHintParams)>> {
    let routes = blocks(hosts, &params.text_document.uri)?;
    Some(
        routes
            .into_iter()
            .filter_map(|route| {
                let range = route.clip_to_local(params.range)?;
                let params = InlayHintParams {
                    work_done_progress_params: params.work_done_progress_params.clone(),
                    text_document: TextDocumentIdentifier {
                        uri: route.key.clone(),
                    },
                    range,
                };
                Some((route, params))
            })
            .collect(),
    )
}

/// An item the client got from this server names a host; the block is the one
/// its name lies in.
pub(crate) fn enter_call_item(hosts: &HostIndex, item: &mut CallHierarchyItem) -> Entered {
    match route(hosts, &item.uri, item.selection_range.start) {
        Routed::Plain => Ok(None),
        Routed::Outside => Err(Outside),
        Routed::Block(route) => {
            item.selection_range = route.range_to_local(item.selection_range).ok_or(Outside)?;
            item.range = route.range_to_local(item.range).ok_or(Outside)?;
            item.uri = route.key.clone();
            Ok(Some(route))
        }
    }
}

// ── Egress: answers in the positions of the request's own document ──

pub(crate) fn hover(route: Option<&Route>, mut hover: Hover) -> Hover {
    if let Some(route) = route {
        hover.range = hover.range.map(|range| route.range_to_host(range));
    }
    hover
}

pub(crate) fn completion(
    route: Option<&Route>,
    mut response: CompletionResponse,
) -> CompletionResponse {
    if let Some(route) = route {
        let items = match &mut response {
            CompletionResponse::Array(items) => items,
            CompletionResponse::List(list) => &mut list.items,
        };
        for item in items {
            completion_item(route, item);
        }
    }
    response
}

fn completion_item(route: &Route, item: &mut CompletionItem) {
    match &mut item.text_edit {
        Some(CompletionTextEdit::Edit(edit)) => edit.range = route.range_to_host(edit.range),
        Some(CompletionTextEdit::InsertAndReplace(edit)) => {
            edit.insert = route.range_to_host(edit.insert);
            edit.replace = route.range_to_host(edit.replace);
        }
        None => {}
    }
    for edit in item.additional_text_edits.iter_mut().flatten() {
        edit.range = route.range_to_host(edit.range);
    }
}

pub(crate) fn highlights(
    route: Option<&Route>,
    mut highlights: Vec<DocumentHighlight>,
) -> Vec<DocumentHighlight> {
    if let Some(route) = route {
        for highlight in &mut highlights {
            highlight.range = route.range_to_host(highlight.range);
        }
    }
    highlights
}

pub(crate) fn prepare_rename(
    route: Option<&Route>,
    mut response: PrepareRenameResponse,
) -> PrepareRenameResponse {
    if let Some(route) = route {
        match &mut response {
            PrepareRenameResponse::Range(range)
            | PrepareRenameResponse::RangeWithPlaceholder { range, .. } => {
                *range = route.range_to_host(*range);
            }
            PrepareRenameResponse::DefaultBehavior { .. } => {}
        }
    }
    response
}

pub(crate) fn inlay_hints(
    hosts: &HostIndex,
    route: Option<&Route>,
    hints: Vec<InlayHint>,
) -> Vec<InlayHint> {
    hints
        .into_iter()
        .map(|mut hint| {
            if let Some(route) = route {
                hint.position = route.to_host(hint.position);
                for edit in hint.text_edits.iter_mut().flatten() {
                    edit.range = route.range_to_host(edit.range);
                }
            }
            if let InlayHintLabel::LabelParts(parts) = &mut hint.label {
                for part in parts {
                    part.location = part.location.take().and_then(|l| location(hosts, l));
                }
            }
            hint
        })
        .collect()
}

pub(crate) fn document_links(
    hosts: &HostIndex,
    route: Option<&Route>,
    links: Vec<DocumentLink>,
) -> Vec<DocumentLink> {
    links
        .into_iter()
        .map(|mut link| {
            if let Some(route) = route {
                link.range = route.range_to_host(link.range);
            }
            link.target = link
                .target
                .take()
                .and_then(|target| document(hosts, target));
            link
        })
        .collect()
}

/// The `src` of the style tags of a host, each a link to the file it names. Their
/// ranges were taken from the host's own text, so unlike a block's they are
/// already in its positions.
pub(crate) fn src_links(hosts: &HostIndex, host: &Uri) -> Vec<DocumentLink> {
    let Some(entry) = hosts.get(host) else {
        return Vec::new();
    };
    entry
        .src_links
        .iter()
        .filter_map(|link| {
            Some(DocumentLink {
                range: link.range,
                target: Some(link.resolve(host)?),
                tooltip: Some(link.target.clone()),
                data: None,
            })
        })
        .collect()
}

pub(crate) fn code_actions(
    hosts: &HostIndex,
    route: Option<&Route>,
    actions: Vec<CodeAction>,
) -> Vec<CodeAction> {
    actions
        .into_iter()
        .map(|mut action| {
            action.edit = action.edit.take().map(|edit| workspace_edit(hosts, edit));
            if let Some(route) = route {
                action.diagnostics = action.diagnostics.take().map(|diagnostics| {
                    diagnostics
                        .into_iter()
                        .map(|diagnostic| diagnostic_to_host(route, diagnostic))
                        .collect()
                });
            }
            action
        })
        .collect()
}

pub(crate) fn outgoing_calls(
    hosts: &HostIndex,
    route: Option<&Route>,
    calls: Vec<CallHierarchyOutgoingCall>,
) -> Vec<CallHierarchyOutgoingCall> {
    calls
        .into_iter()
        .filter_map(|mut call| {
            call.to = call_item(hosts, call.to)?;
            if let Some(route) = route {
                for range in &mut call.from_ranges {
                    *range = route.range_to_host(*range);
                }
            }
            Some(call)
        })
        .collect()
}

// ── Egress: answers that name their documents ───────────────────────

enum Located {
    Plain,
    Block(Route),
    /// A block key whose block is gone.
    Stale,
}

fn locate(hosts: &HostIndex, uri: &Uri) -> Located {
    let Some((host, _)) = key::split(uri) else {
        return Located::Plain;
    };
    hosts
        .get(&host)
        .and_then(|entry| {
            entry
                .blocks
                .iter()
                .find(|slot| slot.key == *uri)
                .map(|slot| Route::of(&host, slot))
        })
        .map_or(Located::Stale, Located::Block)
}

/// The document a client knows `uri` as: a block's host.
fn document(hosts: &HostIndex, uri: Uri) -> Option<Uri> {
    match locate(hosts, &uri) {
        Located::Plain => Some(uri),
        Located::Block(route) => Some(route.host),
        Located::Stale => None,
    }
}

fn place(hosts: &HostIndex, uri: Uri, range: Range) -> Option<(Uri, Range)> {
    match locate(hosts, &uri) {
        Located::Plain => Some((uri, range)),
        Located::Block(route) => Some((route.host.clone(), route.range_to_host(range))),
        Located::Stale => None,
    }
}

pub(crate) fn location(hosts: &HostIndex, location: Location) -> Option<Location> {
    let (uri, range) = place(hosts, location.uri, location.range)?;
    Some(Location { uri, range })
}

pub(crate) fn locations(hosts: &HostIndex, locations: Vec<Location>) -> Vec<Location> {
    locations
        .into_iter()
        .filter_map(|l| location(hosts, l))
        .collect()
}

/// `route` is the block the request was made in: a link's origin range lies in it.
pub(crate) fn goto_definition(
    hosts: &HostIndex,
    route: Option<&Route>,
    response: GotoDefinitionResponse,
) -> Option<GotoDefinitionResponse> {
    Some(match response {
        GotoDefinitionResponse::Scalar(l) => GotoDefinitionResponse::Scalar(location(hosts, l)?),
        GotoDefinitionResponse::Array(l) => GotoDefinitionResponse::Array(locations(hosts, l)),
        GotoDefinitionResponse::Link(links) => GotoDefinitionResponse::Link(
            links
                .into_iter()
                .filter_map(|link| location_link(hosts, route, link))
                .collect(),
        ),
    })
}

fn location_link(
    hosts: &HostIndex,
    route: Option<&Route>,
    mut link: LocationLink,
) -> Option<LocationLink> {
    if let Some(route) = route {
        link.origin_selection_range = link
            .origin_selection_range
            .map(|range| route.range_to_host(range));
    }
    if let Located::Block(target) = locate(hosts, &link.target_uri) {
        link.target_range = target.range_to_host(link.target_range);
        link.target_selection_range = target.range_to_host(link.target_selection_range);
    }
    link.target_uri = document(hosts, link.target_uri)?;
    Some(link)
}

/// The edits of the blocks of one host become one list of edits of that host.
pub(crate) fn workspace_edit(hosts: &HostIndex, mut edit: WorkspaceEdit) -> WorkspaceEdit {
    edit.changes = edit.changes.take().map(|changes| {
        let mut merged: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
        for (uri, mut edits) in changes {
            match locate(hosts, &uri) {
                Located::Plain => merged.entry(uri).or_default().extend(edits),
                Located::Block(route) => {
                    for edit in &mut edits {
                        edit.range = route.range_to_host(edit.range);
                    }
                    let host_edits = merged.entry(route.host).or_default();
                    host_edits.extend(edits);
                    host_edits.sort_by_key(|edit| edit.range.start);
                }
                Located::Stale => {}
            }
        }
        merged
    });
    edit.document_changes = edit.document_changes.take().map(|changes| match changes {
        DocumentChanges::Edits(edits) => DocumentChanges::Edits(
            edits
                .into_iter()
                .filter_map(|edit| text_document_edit(hosts, edit))
                .collect(),
        ),
        DocumentChanges::Operations(operations) => DocumentChanges::Operations(
            operations
                .into_iter()
                .filter_map(|operation| match operation {
                    DocumentChangeOperation::Edit(edit) => {
                        text_document_edit(hosts, edit).map(DocumentChangeOperation::Edit)
                    }
                    DocumentChangeOperation::Op(op) => {
                        resource_op(op).map(DocumentChangeOperation::Op)
                    }
                })
                .collect(),
        ),
    });
    edit
}

fn text_document_edit(hosts: &HostIndex, mut edit: TextDocumentEdit) -> Option<TextDocumentEdit> {
    match locate(hosts, &edit.text_document.uri) {
        Located::Plain => {}
        Located::Block(route) => {
            for edit in &mut edit.edits {
                let range = match edit {
                    OneOf::Left(edit) => &mut edit.range,
                    OneOf::Right(annotated) => &mut annotated.text_edit.range,
                };
                *range = route.range_to_host(*range);
            }
            edit.text_document.uri = route.host;
        }
        Located::Stale => return None,
    }
    Some(edit)
}

/// A block is no file: an operation on one is dropped.
fn resource_op(op: ResourceOp) -> Option<ResourceOp> {
    let on_block = match &op {
        ResourceOp::Create(create) => key::is_block_key(&create.uri),
        ResourceOp::Rename(rename) => {
            key::is_block_key(&rename.old_uri) || key::is_block_key(&rename.new_uri)
        }
        ResourceOp::Delete(delete) => key::is_block_key(&delete.uri),
    };
    (!on_block).then_some(op)
}

pub(crate) fn symbols(
    hosts: &HostIndex,
    symbols: Vec<SymbolInformation>,
) -> Vec<SymbolInformation> {
    symbols
        .into_iter()
        .filter_map(|mut symbol| {
            symbol.location = location(hosts, symbol.location)?;
            Some(symbol)
        })
        .collect()
}

pub(crate) fn call_item(
    hosts: &HostIndex,
    mut item: CallHierarchyItem,
) -> Option<CallHierarchyItem> {
    if let Located::Block(route) = locate(hosts, &item.uri) {
        item.range = route.range_to_host(item.range);
        item.selection_range = route.range_to_host(item.selection_range);
    }
    item.uri = document(hosts, item.uri)?;
    Some(item)
}

pub(crate) fn call_items(
    hosts: &HostIndex,
    items: Vec<CallHierarchyItem>,
) -> Vec<CallHierarchyItem> {
    items
        .into_iter()
        .filter_map(|item| call_item(hosts, item))
        .collect()
}

/// The ranges of a call lie in the document of its caller.
pub(crate) fn incoming_calls(
    hosts: &HostIndex,
    calls: Vec<CallHierarchyIncomingCall>,
) -> Vec<CallHierarchyIncomingCall> {
    calls
        .into_iter()
        .filter_map(|mut call| {
            if let Located::Block(route) = locate(hosts, &call.from.uri) {
                for range in &mut call.from_ranges {
                    *range = route.range_to_host(*range);
                }
            }
            call.from = call_item(hosts, call.from)?;
            Some(call)
        })
        .collect()
}

// ── Diagnostics ─────────────────────────────────────────────────────

/// The diagnostics of a host: those of its blocks, each in the host's positions.
pub(crate) fn host_diagnostics(host: &Uri, blocks: &[BlockSlot]) -> Vec<Diagnostic> {
    blocks
        .iter()
        .flat_map(|slot| {
            let route = Route::of(host, slot);
            slot.diagnostics
                .iter()
                .flatten()
                .map(move |diagnostic| diagnostic_to_host(&route, diagnostic.clone()))
        })
        .collect()
}

/// Related information in the block itself moves with the diagnostic; any in
/// another block is dropped, as its place is not known from here.
fn diagnostic_to_host(route: &Route, mut diagnostic: Diagnostic) -> Diagnostic {
    diagnostic.range = route.range_to_host(diagnostic.range);
    if let Some(related) = &mut diagnostic.related_information {
        related.retain_mut(|info| {
            if info.location.uri == route.key {
                info.location.uri = route.host.clone();
                info.location.range = route.range_to_host(info.location.range);
            }
            !key::is_block_key(&info.location.uri)
        });
    }
    diagnostic
}

// ── The invariant ───────────────────────────────────────────────────

/// Pass an outgoing message through, checking in a debug build that it names no
/// block key.
pub(crate) fn sealed<T: Serialize>(message: T) -> T {
    #[cfg(debug_assertions)]
    if let Ok(json) = serde_json::to_value(&message) {
        assert!(
            !names_block_key(&json),
            "a block key is leaving the process: {json}"
        );
    }
    message
}

/// Whether a string of `json`, a key or a value, is a block key. A string that
/// only mentions one, as the text of a hover may, is none.
#[cfg(debug_assertions)]
fn names_block_key(json: &serde_json::Value) -> bool {
    use serde_json::Value;

    let is_key = |s: &str| s.parse::<Uri>().is_ok_and(|uri| key::is_block_key(&uri));
    match json {
        Value::String(s) => is_key(s),
        Value::Array(items) => items.iter().any(names_block_key),
        Value::Object(fields) => fields.iter().any(|(k, v)| is_key(k) || names_block_key(v)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use expect_test::{Expect, expect};
    use serde_json::json;

    use super::*;
    use crate::embedded::dialect::VUE;
    use crate::embedded::host::HostEntry;
    use crate::embedded::key::block_key;
    use crate::syntax::Syntax;

    const HOST: &str = "file:///p/App.vue";
    const OTHER_HOST: &str = "file:///p/Other.vue";
    const PLAIN: &str = "file:///p/_vars.scss";

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

    fn pos(line: u32, character: u32) -> Position {
        Position::new(line, character)
    }

    fn range(start: (u32, u32), end: (u32, u32)) -> Range {
        Range::new(pos(start.0, start.1), pos(end.0, end.1))
    }

    fn slot(host: &str, ordinal: u32, origin: (u32, u32), end: (u32, u32)) -> BlockSlot {
        BlockSlot {
            key: block_key(&uri(host), ordinal),
            origin: Origin {
                line: origin.0,
                character: origin.1,
            },
            end: pos(end.0, end.1),
            syntax: Syntax::Scss,
            diagnostics: None,
        }
    }

    /// `App.vue` with block 0 from 2:19 to 4:1 and block 2 from 8:0 to 10:0, and
    /// `Other.vue` with block 0 from 1:0 to 3:0.
    fn hosts() -> HostIndex {
        let hosts = HostIndex::new();
        let entry = |blocks| HostEntry {
            version: Some(1),
            dialect: &VUE,
            blocks,
            src_links: Vec::new(),
        };
        hosts.insert(
            uri(HOST),
            entry(vec![
                slot(HOST, 0, (2, 19), (4, 1)),
                slot(HOST, 2, (8, 0), (10, 0)),
            ]),
        );
        hosts.insert(
            uri(OTHER_HOST),
            entry(vec![slot(OTHER_HOST, 0, (1, 0), (3, 0))]),
        );
        hosts
    }

    fn key(host: &str, ordinal: u32) -> String {
        block_key(&uri(host), ordinal).to_string()
    }

    fn from_json<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> T {
        serde_json::from_value(value).unwrap()
    }

    fn show<T: Serialize>(value: &T) -> String {
        format!("{}\n", serde_json::to_string_pretty(value).unwrap())
    }

    /// Positions and ranges on one line each, so that a snapshot reads as a list.
    fn compact(value: &serde_json::Value) -> String {
        fn position(value: &serde_json::Value) -> Option<String> {
            let fields = value.as_object()?;
            (fields.len() == 2).then_some(())?;
            Some(format!(
                "{}:{}",
                fields.get("line")?,
                fields.get("character")?
            ))
        }
        fn walk(value: &serde_json::Value) -> serde_json::Value {
            use serde_json::Value;
            match value {
                Value::Object(fields) => {
                    if let Some(p) = position(value) {
                        return Value::String(p);
                    }
                    if fields.len() == 2
                        && let (Some(start), Some(end)) = (
                            fields.get("start").and_then(position),
                            fields.get("end").and_then(position),
                        )
                    {
                        return Value::String(format!("{start}..{end}"));
                    }
                    Value::Object(fields.iter().map(|(k, v)| (k.clone(), walk(v))).collect())
                }
                Value::Array(items) => Value::Array(items.iter().map(walk).collect()),
                other => other.clone(),
            }
        }
        show(&walk(value))
    }

    /// Check what leaves for a client.
    fn check<T: Serialize>(value: &T, expect: &Expect) {
        let value = sealed(serde_json::to_value(value).unwrap());
        expect.assert_eq(&compact(&value));
    }

    /// Check what goes on to a handler, which is where a block key belongs.
    fn check_entered<T: Serialize>(value: &T, expect: &Expect) {
        expect.assert_eq(&compact(&serde_json::to_value(value).unwrap()));
    }

    fn block_route(ordinal: u32) -> Route {
        let Routed::Block(route) = route(
            &hosts(),
            &uri(HOST),
            if ordinal == 0 { pos(3, 0) } else { pos(9, 0) },
        ) else {
            panic!("no block");
        };
        route
    }

    // ── route ───────────────────────────────────────────────────────

    #[test]
    fn route_finds_the_block_under_a_position() {
        let hosts = hosts();
        let describe = |target: &str, line: u32, character: u32| match route(
            &hosts,
            &uri(target),
            pos(line, character),
        ) {
            Routed::Plain => "plain".to_owned(),
            Routed::Outside => "outside".to_owned(),
            Routed::Block(route) => {
                let local = route.to_local(pos(line, character)).unwrap();
                format!(
                    "{} at {}:{}",
                    route.key.as_str().split_once('#').unwrap().1,
                    local.line,
                    local.character
                )
            }
        };
        let cases = [
            (HOST, 0, 0),
            (HOST, 2, 18),
            (HOST, 2, 19),
            (HOST, 2, 30),
            (HOST, 3, 0),
            (HOST, 4, 1),
            (HOST, 4, 2),
            (HOST, 7, 99),
            (HOST, 8, 0),
            (HOST, 10, 0),
            (HOST, 10, 1),
            (PLAIN, 3, 0),
        ];
        let mut out = String::new();
        for (target, line, character) in cases {
            let name = target.rsplit('/').next().unwrap();
            writeln!(
                out,
                "{name} {line}:{character} -> {}",
                describe(target, line, character)
            )
            .unwrap();
        }
        expect![[r#"
            App.vue 0:0 -> outside
            App.vue 2:18 -> outside
            App.vue 2:19 -> style-0 at 0:0
            App.vue 2:30 -> style-0 at 0:11
            App.vue 3:0 -> style-0 at 1:0
            App.vue 4:1 -> style-0 at 2:1
            App.vue 4:2 -> outside
            App.vue 7:99 -> outside
            App.vue 8:0 -> style-2 at 0:0
            App.vue 10:0 -> style-2 at 2:0
            App.vue 10:1 -> outside
            _vars.scss 3:0 -> plain
        "#]]
        .assert_eq(&out);
    }

    #[test]
    fn block_key_from_a_client_routes_nowhere() {
        let hosts = hosts();
        assert!(matches!(
            route(&hosts, &block_key(&uri(HOST), 0), pos(0, 0)),
            Routed::Outside
        ));
        assert_eq!(blocks(&hosts, &block_key(&uri(HOST), 0)), Some(Vec::new()));
        assert!(is_embedded(&hosts, &block_key(&uri(HOST), 0)));
        assert!(is_embedded(&hosts, &uri(HOST)));
        assert!(!is_embedded(&hosts, &uri(PLAIN)));
    }

    // ── ingress ─────────────────────────────────────────────────────

    #[test]
    fn position_request_enters_its_block() {
        let hosts = hosts();
        let mut params: HoverParams = from_json(json!({
            "textDocument": { "uri": HOST },
            "position": { "line": 2, "character": 25 },
        }));
        let route = enter(&hosts, &mut params).unwrap().unwrap();
        assert_eq!(route.host, uri(HOST));
        check_entered(
            &params,
            &expect![[r#"
                {
                  "position": "0:6",
                  "textDocument": {
                    "uri": "file:///p/App.vue#style-0"
                  }
                }
            "#]],
        );
    }

    #[test]
    fn every_position_request_enters_alike() {
        fn entered<P: AtPosition>(hosts: &HostIndex, mut params: P) -> (String, Position) {
            enter(hosts, &mut params).unwrap().unwrap();
            let at = params.at();
            (at.text_document.uri.to_string(), at.position)
        }

        let hosts = hosts();
        let at = json!({
            "textDocument": { "uri": HOST },
            "position": { "line": 9, "character": 4 },
        });
        let with = |extra: serde_json::Value| {
            let mut params = at.clone();
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            params
        };
        let results = [
            entered::<TextDocumentPositionParams>(&hosts, from_json(at.clone())),
            entered::<HoverParams>(&hosts, from_json(at.clone())),
            entered::<GotoDefinitionParams>(&hosts, from_json(at.clone())),
            entered::<SignatureHelpParams>(&hosts, from_json(at.clone())),
            entered::<DocumentHighlightParams>(&hosts, from_json(at.clone())),
            entered::<CallHierarchyPrepareParams>(&hosts, from_json(at.clone())),
            entered::<CompletionParams>(&hosts, from_json(at.clone())),
            entered::<RenameParams>(&hosts, from_json(with(json!({ "newName": "x" })))),
            entered::<ReferenceParams>(
                &hosts,
                from_json(with(json!({ "context": { "includeDeclaration": true } }))),
            ),
        ];
        for result in results {
            assert_eq!(result, (key(HOST, 2), pos(1, 4)));
        }
    }

    #[test]
    fn request_outside_the_blocks_does_not_enter() {
        let hosts = hosts();
        let mut params: HoverParams = from_json(json!({
            "textDocument": { "uri": HOST },
            "position": { "line": 0, "character": 3 },
        }));
        assert!(enter(&hosts, &mut params).is_err());
    }

    #[test]
    fn request_on_a_plain_document_is_left_alone() {
        let hosts = hosts();
        let before = json!({
            "textDocument": { "uri": PLAIN },
            "position": { "line": 9, "character": 4 },
        });
        let mut params: HoverParams = from_json(before.clone());
        assert_eq!(enter(&hosts, &mut params).unwrap(), None);
        assert_eq!(serde_json::to_value(&params).unwrap(), before);
    }

    #[test]
    fn code_action_enters_with_its_range_and_its_blocks_diagnostics() {
        let hosts = hosts();
        let diagnostic = |start: (u32, u32), end: (u32, u32), message: &str| json!({ "range": range(start, end), "message": message });
        let mut params: CodeActionParams = from_json(json!({
            "textDocument": { "uri": HOST },
            "range": range((2, 21), (6, 0)),
            "context": { "diagnostics": [
                diagnostic((2, 21), (2, 25), "in the block, on its first line"),
                diagnostic((3, 2), (3, 6), "in the block"),
                diagnostic((0, 0), (0, 5), "in the template"),
                diagnostic((9, 0), (9, 5), "in the other block"),
                diagnostic((4, 0), (5, 0), "running out of the block"),
            ] },
        }));
        enter_code_action(&hosts, &mut params).unwrap().unwrap();
        expect![[r#"
            {
              "context": {
                "diagnostics": [
                  {
                    "message": "in the block, on its first line",
                    "range": "0:2..0:6"
                  },
                  {
                    "message": "in the block",
                    "range": "1:2..1:6"
                  }
                ]
              },
              "range": "0:2..2:1",
              "textDocument": {
                "uri": "file:///p/App.vue#style-0"
              }
            }
        "#]]
        .assert_eq(&compact(&serde_json::to_value(&params).unwrap()));

        let mut outside: CodeActionParams = from_json(json!({
            "textDocument": { "uri": HOST },
            "range": range((1, 0), (3, 0)),
            "context": { "diagnostics": [] },
        }));
        assert!(enter_code_action(&hosts, &mut outside).is_err());
    }

    #[test]
    fn inlay_hints_enter_every_block_in_the_range() {
        let hosts = hosts();
        let request = |start, end| {
            let params: InlayHintParams = from_json(json!({
                "textDocument": { "uri": HOST },
                "range": range(start, end),
            }));
            enter_inlay_hints(&hosts, &params).map(|requests| {
                requests
                    .into_iter()
                    .map(|(_, params)| serde_json::to_value(params).unwrap())
                    .collect::<Vec<_>>()
            })
        };
        check(
            &request((0, 0), (99, 0))
                .unwrap()
                .iter()
                .map(|p| p["range"].clone())
                .collect::<Vec<_>>(),
            &expect![[r#"
                [
                  "0:0..2:1",
                  "0:0..2:0"
                ]
            "#]],
        );
        check(
            &request((3, 4), (8, 7))
                .unwrap()
                .iter()
                .map(|p| p["range"].clone())
                .collect::<Vec<_>>(),
            &expect![[r#"
                [
                  "1:4..2:1",
                  "0:0..0:7"
                ]
            "#]],
        );
        assert_eq!(request((5, 0), (7, 0)), Some(Vec::new()));
        let plain: InlayHintParams = from_json(json!({
            "textDocument": { "uri": PLAIN },
            "range": range((0, 0), (9, 0)),
        }));
        assert!(enter_inlay_hints(&hosts, &plain).is_none());
    }

    fn call_item_json(target: &str, full: Range, name: Range) -> serde_json::Value {
        json!({
            "name": "f", "kind": 12, "uri": target,
            "range": full, "selectionRange": name,
            "data": { "kind": "function" },
        })
    }

    #[test]
    fn call_item_enters_the_block_of_its_name() {
        let hosts = hosts();
        let mut item: CallHierarchyItem = from_json(call_item_json(
            HOST,
            range((8, 0), (9, 12)),
            range((8, 10), (8, 11)),
        ));
        enter_call_item(&hosts, &mut item).unwrap().unwrap();
        check_entered(
            &item,
            &expect![[r#"
                {
                  "data": {
                    "kind": "function"
                  },
                  "kind": 12,
                  "name": "f",
                  "range": "0:0..1:12",
                  "selectionRange": "0:10..0:11",
                  "uri": "file:///p/App.vue#style-2"
                }
            "#]],
        );
    }

    // ── egress ──────────────────────────────────────────────────────

    #[test]
    fn hover_range_moves_to_the_host() {
        let answer: Hover = from_json(json!({
            "contents": { "kind": "markdown", "value": "$a" },
            "range": range((0, 2), (0, 4)),
        }));
        check(
            &hover(Some(&block_route(0)), answer.clone()),
            &expect![[r#"
                {
                  "contents": {
                    "kind": "markdown",
                    "value": "$a"
                  },
                  "range": "2:21..2:23"
                }
            "#]],
        );
        assert_eq!(hover(None, answer.clone()), answer);
    }

    #[test]
    fn completion_edits_move_to_the_host() {
        let answer: CompletionResponse = from_json(json!([
            { "label": "plain" },
            {
                "label": "edit",
                "textEdit": { "range": range((1, 2), (1, 5)), "newText": "x" },
                "additionalTextEdits": [{ "range": range((0, 0), (0, 0)), "newText": "@use" }],
            },
            {
                "label": "insert-replace",
                "textEdit": {
                    "insert": range((0, 1), (0, 2)),
                    "replace": range((0, 1), (0, 4)),
                    "newText": "y",
                },
            },
        ]));
        check(
            &completion(Some(&block_route(0)), answer),
            &expect![[r#"
                [
                  {
                    "label": "plain"
                  },
                  {
                    "additionalTextEdits": [
                      {
                        "newText": "@use",
                        "range": "2:19..2:19"
                      }
                    ],
                    "label": "edit",
                    "textEdit": {
                      "newText": "x",
                      "range": "3:2..3:5"
                    }
                  },
                  {
                    "label": "insert-replace",
                    "textEdit": {
                      "insert": "2:20..2:21",
                      "newText": "y",
                      "replace": "2:20..2:23"
                    }
                  }
                ]
            "#]],
        );
    }

    #[test]
    fn completion_list_moves_as_an_array_does() {
        let answer: CompletionResponse = from_json(json!({
            "isIncomplete": false,
            "items": [{
                "label": "edit",
                "textEdit": { "range": range((1, 2), (1, 5)), "newText": "x" },
            }],
        }));
        check(
            &completion(Some(&block_route(2)), answer),
            &expect![[r#"
                {
                  "isIncomplete": false,
                  "items": [
                    {
                      "label": "edit",
                      "textEdit": {
                        "newText": "x",
                        "range": "9:2..9:5"
                      }
                    }
                  ]
                }
            "#]],
        );
    }

    #[test]
    fn highlights_and_prepare_rename_move_to_the_host() {
        let answer: Vec<DocumentHighlight> = from_json(json!([
            { "range": range((0, 0), (0, 2)), "kind": 3 },
            { "range": range((1, 4), (1, 6)), "kind": 2 },
        ]));
        check(
            &highlights(Some(&block_route(0)), answer),
            &expect![[r#"
                [
                  {
                    "kind": 3,
                    "range": "2:19..2:21"
                  },
                  {
                    "kind": 2,
                    "range": "3:4..3:6"
                  }
                ]
            "#]],
        );

        let answers: Vec<PrepareRenameResponse> = vec![
            from_json(json!(range((1, 1), (1, 3)))),
            from_json(json!({ "range": range((0, 1), (0, 3)), "placeholder": "a" })),
            from_json(json!({ "defaultBehavior": true })),
        ];
        let route = block_route(0);
        check(
            &answers
                .into_iter()
                .map(|answer| prepare_rename(Some(&route), answer))
                .collect::<Vec<_>>(),
            &expect![[r#"
                [
                  "3:1..3:3",
                  {
                    "placeholder": "a",
                    "range": "2:20..2:22"
                  },
                  {
                    "defaultBehavior": true
                  }
                ]
            "#]],
        );
    }

    #[test]
    fn inlay_hints_move_to_the_host() {
        let answer: Vec<InlayHint> = from_json(json!([
            { "position": pos(0, 5), "label": "a:" },
            {
                "position": pos(1, 5),
                "label": [
                    { "value": "b", "location": { "uri": key(HOST, 2), "range": range((1, 0), (1, 1)) } },
                    { "value": "gone", "location": { "uri": key(HOST, 7), "range": range((1, 0), (1, 1)) } },
                ],
                "textEdits": [{ "range": range((1, 5), (1, 5)), "newText": "$b: " }],
            },
        ]));
        check(
            &inlay_hints(&hosts(), Some(&block_route(0)), answer),
            &expect![[r#"
                [
                  {
                    "label": "a:",
                    "position": "2:24"
                  },
                  {
                    "label": [
                      {
                        "location": {
                          "range": "9:0..9:1",
                          "uri": "file:///p/App.vue"
                        },
                        "value": "b"
                      },
                      {
                        "value": "gone"
                      }
                    ],
                    "position": "3:5",
                    "textEdits": [
                      {
                        "newText": "$b: ",
                        "range": "3:5..3:5"
                      }
                    ]
                  }
                ]
            "#]],
        );
    }

    #[test]
    fn document_links_move_to_the_host() {
        let answer: Vec<DocumentLink> = from_json(json!([
            { "range": range((0, 5), (0, 13)), "target": PLAIN, "tooltip": "vars" },
            { "range": range((1, 5), (1, 13)), "target": key(OTHER_HOST, 0) },
            { "range": range((2, 0), (2, 1)), "target": key(OTHER_HOST, 5) },
        ]));
        check(
            &document_links(&hosts(), Some(&block_route(2)), answer),
            &expect![[r#"
                [
                  {
                    "range": "8:5..8:13",
                    "target": "file:///p/_vars.scss",
                    "tooltip": "vars"
                  },
                  {
                    "range": "9:5..9:13",
                    "target": "file:///p/Other.vue"
                  },
                  {
                    "range": "10:0..10:0"
                  }
                ]
            "#]],
        );
    }

    #[test]
    fn locations_move_to_the_hosts_of_their_blocks() {
        let answer: Vec<Location> = from_json(json!([
            { "uri": PLAIN, "range": range((0, 0), (0, 2)) },
            { "uri": key(HOST, 0), "range": range((0, 0), (0, 2)) },
            { "uri": key(HOST, 2), "range": range((1, 3), (1, 5)) },
            { "uri": key(OTHER_HOST, 0), "range": range((1, 3), (1, 5)) },
            { "uri": key(HOST, 1), "range": range((0, 0), (0, 2)) },
            { "uri": key("file:///p/Closed.vue", 0), "range": range((0, 0), (0, 2)) },
        ]));
        check(
            &locations(&hosts(), answer),
            &expect![[r#"
                [
                  {
                    "range": "0:0..0:2",
                    "uri": "file:///p/_vars.scss"
                  },
                  {
                    "range": "2:19..2:21",
                    "uri": "file:///p/App.vue"
                  },
                  {
                    "range": "9:3..9:5",
                    "uri": "file:///p/App.vue"
                  },
                  {
                    "range": "2:3..2:5",
                    "uri": "file:///p/Other.vue"
                  }
                ]
            "#]],
        );
    }

    #[test]
    fn goto_definition_moves_in_each_of_its_shapes() {
        let hosts = hosts();
        let target = json!({ "uri": key(HOST, 2), "range": range((1, 3), (1, 5)) });
        let stale = json!({ "uri": key(HOST, 9), "range": range((1, 3), (1, 5)) });
        let link = |target: String| {
            json!({
                "originSelectionRange": range((0, 1), (0, 3)),
                "targetUri": target,
                "targetRange": range((0, 0), (1, 9)),
                "targetSelectionRange": range((0, 1), (0, 3)),
            })
        };
        let route = block_route(0);
        let moved = |answer: serde_json::Value| {
            goto_definition(&hosts, Some(&route), from_json(answer))
                .map(|answer| serde_json::to_value(answer).unwrap())
        };
        assert_eq!(moved(stale.clone()), None);
        check(
            &[
                moved(target.clone()),
                moved(json!([target, stale])),
                moved(json!([
                    link(key(HOST, 2)),
                    link(PLAIN.to_owned()),
                    link(key(HOST, 9))
                ])),
            ],
            &expect![[r#"
                [
                  {
                    "range": "9:3..9:5",
                    "uri": "file:///p/App.vue"
                  },
                  [
                    {
                      "range": "9:3..9:5",
                      "uri": "file:///p/App.vue"
                    }
                  ],
                  [
                    {
                      "originSelectionRange": "2:20..2:22",
                      "targetRange": "8:0..9:9",
                      "targetSelectionRange": "8:1..8:3",
                      "targetUri": "file:///p/App.vue"
                    },
                    {
                      "originSelectionRange": "2:20..2:22",
                      "targetRange": "0:0..1:9",
                      "targetSelectionRange": "0:1..0:3",
                      "targetUri": "file:///p/_vars.scss"
                    }
                  ]
                ]
            "#]],
        );
    }

    #[test]
    fn workspace_edit_merges_the_blocks_of_a_host() {
        let edit = |start, end, text: &str| json!({ "range": range(start, end), "newText": text });
        let mut changes = serde_json::Map::new();
        changes.insert(PLAIN.to_owned(), json!([edit((0, 1), (0, 2), "plain")]));
        changes.insert(
            key(HOST, 2),
            json!([edit((0, 1), (0, 2), "c"), edit((1, 1), (1, 2), "d")]),
        );
        changes.insert(
            key(HOST, 0),
            json!([edit((0, 1), (0, 2), "a"), edit((1, 1), (1, 2), "b")]),
        );
        changes.insert(key(OTHER_HOST, 0), json!([edit((0, 1), (0, 2), "other")]));
        changes.insert(key(HOST, 4), json!([edit((0, 1), (0, 2), "gone")]));
        let answer: WorkspaceEdit = from_json(json!({ "changes": changes }));
        check(
            &workspace_edit(&hosts(), answer),
            &expect![[r#"
                {
                  "changes": {
                    "file:///p/App.vue": [
                      {
                        "newText": "a",
                        "range": "2:20..2:21"
                      },
                      {
                        "newText": "b",
                        "range": "3:1..3:2"
                      },
                      {
                        "newText": "c",
                        "range": "8:1..8:2"
                      },
                      {
                        "newText": "d",
                        "range": "9:1..9:2"
                      }
                    ],
                    "file:///p/Other.vue": [
                      {
                        "newText": "other",
                        "range": "1:1..1:2"
                      }
                    ],
                    "file:///p/_vars.scss": [
                      {
                        "newText": "plain",
                        "range": "0:1..0:2"
                      }
                    ]
                  }
                }
            "#]],
        );
    }

    #[test]
    fn workspace_edit_document_changes_move_too() {
        let text_edit = |target: String| {
            json!({
                "textDocument": { "uri": target, "version": null },
                "edits": [
                    { "range": range((1, 1), (1, 2)), "newText": "a" },
                    { "range": range((0, 1), (0, 2)), "newText": "b" },
                ],
            })
        };
        let hosts = hosts();
        let edits: WorkspaceEdit = from_json(json!({
            "documentChanges": [text_edit(key(HOST, 0)), text_edit(key(HOST, 5))],
        }));
        let operations: WorkspaceEdit = from_json(json!({
            "documentChanges": [
                text_edit(key(HOST, 2)),
                { "kind": "create", "uri": PLAIN },
                { "kind": "delete", "uri": key(HOST, 0) },
                { "kind": "rename", "oldUri": PLAIN, "newUri": key(HOST, 0) },
            ],
        }));
        check(
            &[
                workspace_edit(&hosts, edits),
                workspace_edit(&hosts, operations),
            ],
            &expect![[r#"
                [
                  {
                    "documentChanges": [
                      {
                        "edits": [
                          {
                            "newText": "a",
                            "range": "3:1..3:2"
                          },
                          {
                            "newText": "b",
                            "range": "2:20..2:21"
                          }
                        ],
                        "textDocument": {
                          "uri": "file:///p/App.vue",
                          "version": null
                        }
                      }
                    ]
                  },
                  {
                    "documentChanges": [
                      {
                        "edits": [
                          {
                            "newText": "a",
                            "range": "9:1..9:2"
                          },
                          {
                            "newText": "b",
                            "range": "8:1..8:2"
                          }
                        ],
                        "textDocument": {
                          "uri": "file:///p/App.vue",
                          "version": null
                        }
                      },
                      {
                        "kind": "create",
                        "uri": "file:///p/_vars.scss"
                      }
                    ]
                  }
                ]
            "#]],
        );
    }

    #[test]
    fn edit_past_the_end_of_a_block_stays_in_it() {
        let mut changes = serde_json::Map::new();
        changes.insert(
            key(HOST, 0),
            json!([{ "range": range((3, 0), (3, 0)), "newText": "@use \"a\";\n" }]),
        );
        let answer: WorkspaceEdit = from_json(json!({ "changes": changes }));
        check(
            &workspace_edit(&hosts(), answer),
            &expect![[r#"
                {
                  "changes": {
                    "file:///p/App.vue": [
                      {
                        "newText": "@use \"a\";\n",
                        "range": "4:1..4:1"
                      }
                    ]
                  }
                }
            "#]],
        );
    }

    #[test]
    fn code_action_moves_its_edit_and_its_diagnostics() {
        let mut changes = serde_json::Map::new();
        changes.insert(
            key(HOST, 0),
            json!([{ "range": range((0, 0), (0, 0)), "newText": "@use \"a\";\n" }]),
        );
        let answer: Vec<CodeAction> = from_json(json!([{
            "title": "Add `@use`",
            "kind": "quickfix",
            "diagnostics": [{
                "range": range((1, 2), (1, 4)),
                "message": "undefined variable",
                "relatedInformation": [
                    { "location": { "uri": key(HOST, 0), "range": range((0, 3), (0, 4)) }, "message": "here" },
                    { "location": { "uri": key(HOST, 2), "range": range((0, 3), (0, 4)) }, "message": "there" },
                    { "location": { "uri": PLAIN, "range": range((0, 3), (0, 4)) }, "message": "elsewhere" },
                ],
            }],
            "edit": { "changes": changes },
        }]));
        check(
            &code_actions(&hosts(), Some(&block_route(0)), answer),
            &expect![[r#"
                [
                  {
                    "diagnostics": [
                      {
                        "message": "undefined variable",
                        "range": "3:2..3:4",
                        "relatedInformation": [
                          {
                            "location": {
                              "range": "2:22..2:23",
                              "uri": "file:///p/App.vue"
                            },
                            "message": "here"
                          },
                          {
                            "location": {
                              "range": "0:3..0:4",
                              "uri": "file:///p/_vars.scss"
                            },
                            "message": "elsewhere"
                          }
                        ]
                      }
                    ],
                    "edit": {
                      "changes": {
                        "file:///p/App.vue": [
                          {
                            "newText": "@use \"a\";\n",
                            "range": "2:19..2:19"
                          }
                        ]
                      }
                    },
                    "kind": "quickfix",
                    "title": "Add `@use`"
                  }
                ]
            "#]],
        );
    }

    #[test]
    fn symbols_move_to_the_hosts_of_their_blocks() {
        let symbol = |target: String| {
            json!({
                "name": "a", "kind": 13,
                "location": { "uri": target, "range": range((1, 0), (1, 2)) },
                "containerName": "App.vue",
            })
        };
        let answer: Vec<SymbolInformation> = from_json(json!([
            symbol(key(HOST, 2)),
            symbol(PLAIN.to_owned()),
            symbol(key(HOST, 3)),
        ]));
        check(
            &symbols(&hosts(), answer),
            &expect![[r#"
                [
                  {
                    "containerName": "App.vue",
                    "kind": 13,
                    "location": {
                      "range": "9:0..9:2",
                      "uri": "file:///p/App.vue"
                    },
                    "name": "a"
                  },
                  {
                    "containerName": "App.vue",
                    "kind": 13,
                    "location": {
                      "range": "1:0..1:2",
                      "uri": "file:///p/_vars.scss"
                    },
                    "name": "a"
                  }
                ]
            "#]],
        );
    }

    #[test]
    fn call_hierarchy_moves_items_and_the_ranges_of_their_calls() {
        let hosts = hosts();
        let item = |target: String| {
            from_json::<CallHierarchyItem>(call_item_json(
                &target,
                range((0, 0), (1, 12)),
                range((0, 10), (0, 11)),
            ))
        };
        let brief = |item: &CallHierarchyItem| json!({ "uri": item.uri, "range": item.range, "name": item.selection_range });

        let prepared = call_items(
            &hosts,
            vec![
                item(key(HOST, 2)),
                item(PLAIN.to_owned()),
                item(key(HOST, 6)),
            ],
        );
        let incoming = incoming_calls(
            &hosts,
            vec![
                CallHierarchyIncomingCall {
                    from: item(key(HOST, 0)),
                    from_ranges: vec![range((1, 2), (1, 5))],
                },
                CallHierarchyIncomingCall {
                    from: item(PLAIN.to_owned()),
                    from_ranges: vec![range((1, 2), (1, 5))],
                },
                CallHierarchyIncomingCall {
                    from: item(key(HOST, 6)),
                    from_ranges: vec![range((1, 2), (1, 5))],
                },
            ],
        );
        let outgoing = outgoing_calls(
            &hosts,
            Some(&block_route(0)),
            vec![CallHierarchyOutgoingCall {
                to: item(key(OTHER_HOST, 0)),
                from_ranges: vec![range((1, 2), (1, 5))],
            }],
        );
        check(
            &json!({
                "prepared": prepared.iter().map(brief).collect::<Vec<_>>(),
                "incoming": incoming
                    .iter()
                    .map(|call| json!({ "from": brief(&call.from), "ranges": call.from_ranges }))
                    .collect::<Vec<_>>(),
                "outgoing": outgoing
                    .iter()
                    .map(|call| json!({ "to": brief(&call.to), "ranges": call.from_ranges }))
                    .collect::<Vec<_>>(),
            }),
            &expect![[r#"
                {
                  "incoming": [
                    {
                      "from": {
                        "name": "2:29..2:30",
                        "range": "2:19..3:12",
                        "uri": "file:///p/App.vue"
                      },
                      "ranges": [
                        "3:2..3:5"
                      ]
                    },
                    {
                      "from": {
                        "name": "0:10..0:11",
                        "range": "0:0..1:12",
                        "uri": "file:///p/_vars.scss"
                      },
                      "ranges": [
                        "1:2..1:5"
                      ]
                    }
                  ],
                  "outgoing": [
                    {
                      "ranges": [
                        "3:2..3:5"
                      ],
                      "to": {
                        "name": "1:10..1:11",
                        "range": "1:0..2:12",
                        "uri": "file:///p/Other.vue"
                      }
                    }
                  ],
                  "prepared": [
                    {
                      "name": "8:10..8:11",
                      "range": "8:0..9:12",
                      "uri": "file:///p/App.vue"
                    },
                    {
                      "name": "0:10..0:11",
                      "range": "0:0..1:12",
                      "uri": "file:///p/_vars.scss"
                    }
                  ]
                }
            "#]],
        );
    }

    #[test]
    fn host_diagnostics_gather_the_blocks_in_host_positions() {
        let diagnostic = |start, end, message: &str| -> Diagnostic {
            from_json(json!({
                "range": range(start, end),
                "severity": 1,
                "source": "sass-analyzer",
                "message": message,
            }))
        };
        let mut first = slot(HOST, 0, (2, 19), (4, 1));
        first.diagnostics = Some(vec![
            diagnostic((0, 0), (0, 3), "first line"),
            diagnostic((1, 0), (1, 3), "second line"),
        ]);
        let unchecked = slot(HOST, 1, (6, 0), (7, 0));
        let mut last = slot(HOST, 2, (8, 0), (10, 0));
        last.diagnostics = Some(vec![diagnostic((1, 4), (1, 5), "other block")]);
        check(
            &host_diagnostics(&uri(HOST), &[first, unchecked, last]),
            &expect![[r#"
                [
                  {
                    "message": "first line",
                    "range": "2:19..2:22",
                    "severity": 1,
                    "source": "sass-analyzer"
                  },
                  {
                    "message": "second line",
                    "range": "3:0..3:3",
                    "severity": 1,
                    "source": "sass-analyzer"
                  },
                  {
                    "message": "other block",
                    "range": "9:4..9:5",
                    "severity": 1,
                    "source": "sass-analyzer"
                  }
                ]
            "#]],
        );
    }

    // ── the invariant ───────────────────────────────────────────────

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "a block key is leaving the process")]
    fn sealed_catches_a_block_key_as_a_value() {
        sealed(json!({ "location": { "uri": key(HOST, 0) } }));
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "a block key is leaving the process")]
    fn sealed_catches_a_block_key_as_a_map_key() {
        let mut changes = serde_json::Map::new();
        changes.insert(key(HOST, 0), json!([]));
        sealed(json!({ "changes": changes }));
    }

    #[test]
    fn sealed_passes_text_that_only_mentions_a_fragment() {
        sealed(json!({
            "uri": HOST,
            "value": "#style-1 { color: red }",
            "doc": "see file:///p/App.vue#style-0 for more",
            "fragment": "file:///p/App.vue#style-guide",
        }));
    }
}

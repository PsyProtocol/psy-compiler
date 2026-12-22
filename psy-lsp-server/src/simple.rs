use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard},
    vec,
};

use dargo::resolve_crate_path_graph;
use psy_ast::{Position, Program, TextPosition, TextRange};
use psy_common::{FileId, Graph};
use psy_interpreter::Interpreter;
use psy_package::{
    files::{find_file_manifest_root, get_package_manifest},
    resolve_workspace_from_toml,
};
use psy_sema::{TypeCheckError, TypeCheckerVisitorContext};
use psy_vm::dpn::ops::{exec_context::QExecContext, sym_felt::SymFeltRef};
use tower_lsp::{
    jsonrpc::{Error as TError, Result as TResult},
    lsp_types::{
        CompletionParams, CompletionResponse, Diagnostic, DiagnosticSeverity, DidChangeConfigurationParams, DidChangeTextDocumentParams,
        DidChangeWatchedFilesParams, DidChangeWorkspaceFoldersParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
        DidSaveTextDocumentParams, DocumentFormattingParams, GotoDefinitionParams, GotoDefinitionResponse, Hover, HoverContents, HoverParams,
        InitializeParams, InitializeResult, InitializedParams, Location, MarkupContent, MarkupKind, OneOf, Range, ReferenceParams,
        TextDocumentContentChangeEvent, TextDocumentSyncCapability, TextDocumentSyncKind, TextDocumentSyncOptions, TextDocumentSyncSaveOptions,
        TextEdit, Url,
    },
    Client, LanguageServer,
};

use crate::{
    error::{QLspError, QLspResult},
    utils::{end_position, position_to_byte_offset, span_to_range},
};

#[derive(Debug, Clone)]
pub struct DiagnosticBundle {
    pub uri: Option<Url>,
    pub diagnostics: Vec<Diagnostic>,
}

pub struct QLspSimple {
    client: Client,
    ctx: Arc<RwLock<TypeCheckerVisitorContext<SymFeltRef, QExecContext>>>,
    root_path: Arc<RwLock<PathBuf>>,
    crate_path_graph_cache: Arc<RwLock<HashMap<PathBuf, Graph<PathBuf>>>>,
    last_diagnostics: Arc<RwLock<Option<DiagnosticBundle>>>,
    documents: Arc<RwLock<HashMap<PathBuf, String>>>,
}

impl QLspSimple {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            ctx: Arc::new(RwLock::new(TypeCheckerVisitorContext::new(Program::new()))),
            root_path: Arc::new(RwLock::new(PathBuf::new())),
            crate_path_graph_cache: Arc::new(RwLock::new(HashMap::new())),
            last_diagnostics: Arc::new(RwLock::new(None)),
            documents: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn get_document_text(&self, path: &Path) -> Option<String> {
        let key = canonical_or_raw(path);
        self.documents.read().ok().and_then(|docs| docs.get(&key).cloned())
    }

    fn set_document_text(&self, path: &Path, text: String) {
        let key = canonical_or_raw(path);
        let mut docs = self.documents.write().unwrap_or_else(|poisoned| {
            self.documents.clear_poison();
            poisoned.into_inner()
        });
        docs.insert(key, text);
    }

    fn remove_document_text(&self, path: &Path) {
        let key = canonical_or_raw(path);
        let mut docs = self.documents.write().unwrap_or_else(|poisoned| {
            self.documents.clear_poison();
            poisoned.into_inner()
        });
        docs.remove(&key);
    }

    pub fn get_ctx_read(&self) -> RwLockReadGuard<'_, TypeCheckerVisitorContext<SymFeltRef, QExecContext>> {
        self.ctx.read().unwrap_or_else(|poisoned| {
            self.ctx.clear_poison();
            poisoned.into_inner()
        })
    }

    pub fn get_ctx_write(&self) -> RwLockWriteGuard<'_, TypeCheckerVisitorContext<SymFeltRef, QExecContext>> {
        self.ctx.write().unwrap_or_else(|poisoned| {
            self.ctx.clear_poison();
            poisoned.into_inner()
        })
    }

    pub fn get_root_path(&self) -> PathBuf {
        self.root_path
            .read()
            .unwrap_or_else(|poisoned| {
                self.root_path.clear_poison();
                poisoned.into_inner()
            })
            .clone()
    }
    pub fn root_uri(&self) -> Option<Url> {
        let path = self.get_root_path();
        Url::from_file_path(path).ok()
    }
    pub fn client(&self) -> &Client {
        &self.client
    }
    pub fn set_root_path(&self, path: &PathBuf) -> QLspResult<()> {
        let mut locked = self
            .root_path
            .write()
            .map_err(|e| QLspError::Internal(format!("Failed to lock root_path (poisoned): {}", e)))?;
        *locked = path.clone();
        Ok(())
    }
    pub fn set_ctx(&self, new_ctx: TypeCheckerVisitorContext<SymFeltRef, QExecContext>) -> QLspResult<()> {
        let mut ctx = self.get_ctx_write();
        *ctx = new_ctx;
        Ok(())
    }

    pub fn get_cached_crate_path_graph(&self, path: &PathBuf) -> Option<Graph<PathBuf>> {
        self.crate_path_graph_cache.read().ok().and_then(|map| map.get(path).cloned())
    }
    pub fn set_crate_path_graph_cache(&self, path: PathBuf, graph: Graph<PathBuf>) {
        let mut map = self.crate_path_graph_cache.write().unwrap_or_else(|poisoned| {
            self.crate_path_graph_cache.clear_poison();
            poisoned.into_inner()
        });
        map.insert(path, graph);
    }
    pub fn clear_all_crate_path_graph_cache(&self) {
        let mut map = self.crate_path_graph_cache.write().unwrap_or_else(|poisoned| {
            self.crate_path_graph_cache.clear_poison();
            poisoned.into_inner()
        });
        map.clear();
    }
    pub fn remove_crate_path_graph_cache(&self, path: &PathBuf) {
        let mut map = self.crate_path_graph_cache.write().unwrap_or_else(|poisoned| {
            self.crate_path_graph_cache.clear_poison();
            poisoned.into_inner()
        });
        map.remove(path);
    }

    pub fn set_last_diagnostics(&self, bundle: DiagnosticBundle) {
        let mut guard = self.last_diagnostics.write().unwrap_or_else(|poisoned| {
            self.last_diagnostics.clear_poison();
            poisoned.into_inner()
        });
        *guard = Some(bundle);
    }

    pub fn get_last_diagnostics(&self) -> Option<DiagnosticBundle> {
        self.last_diagnostics.read().ok().and_then(|guard| guard.clone())
    }

    pub fn clear_last_diagnostics(&self) {
        let mut guard = self.last_diagnostics.write().unwrap_or_else(|poisoned| {
            self.last_diagnostics.clear_poison();
            poisoned.into_inner()
        });
        *guard = None;
    }
    pub async fn maybe_publish_cached_diagnostics(&self, uri: &Url) {
        if let Some(bundle) = self.get_last_diagnostics() {
            if let Some(bundle_uri) = &bundle.uri {
                if bundle_uri == uri {
                    eprintln!("[diagnostics] Re-publishing cached diagnostics for {:?}", uri);
                    self.client.publish_diagnostics(uri.clone(), bundle.diagnostics, None).await;
                }
            }
        }
    }
    pub async fn clear_cached_diagnostics(&self) {
        let uri_opt = self.get_last_diagnostics().and_then(|bundle| bundle.uri.clone());

        if uri_opt.is_some() {
            self.clear_last_diagnostics();
        }

        if let Some(uri) = uri_opt {
            eprintln!("[diagnostics] Clearing cached diagnostics for {:?}", uri);
            self.client.publish_diagnostics(uri, vec![], None).await;
        }
    }
    pub fn is_ready(&self) -> bool {
        let ctx = self.get_ctx_read();
        !ctx.symbols.is_empty()
    }

    pub fn resolve_file_id(&self, path: &PathBuf) -> QLspResult<FileId> {
        let ctx_guard = self.get_ctx_read();
        ctx_guard
            .program
            .file_resolver
            .resolve_id(path)
            .ok_or_else(|| QLspError::FileIdNotFound(path.clone()))
    }

    pub async fn init_and_publish_diagnostics(&self, root_path: &PathBuf) -> TResult<()> {
        match self.collect_diagnostics_sync(root_path) {
            Ok(bundle) => {
                eprintln!("[diagnostics] Start publishing diagnostics");
                eprintln!("[diagnostics] URI: {:?}", bundle.uri);
                eprintln!("[diagnostics] Payload: {:?}", bundle.diagnostics);

                if let Some(uri) = &bundle.uri {
                    if let Some(prev_uri) = self.get_last_diagnostics().and_then(|prev| prev.uri) {
                        if prev_uri != *uri {
                            self.client.publish_diagnostics(prev_uri, vec![], None).await;
                        }
                    }
                    self.client.publish_diagnostics(uri.clone(), bundle.diagnostics.clone(), None).await;
                    self.set_last_diagnostics(bundle.clone());

                    eprintln!("[diagnostics] Publish finished");
                } else {
                    self.clear_cached_diagnostics().await;
                    eprintln!("[diagnostics] No URI in bundle, skipping publish and clearing cache");
                }
            }
            Err(err) => {
                eprintln!("[diagnostics] Failed to collect diagnostics: {:?}", err);
                self.clear_cached_diagnostics().await;

                let _ = self
                    .client
                    .log_message(tower_lsp::lsp_types::MessageType::ERROR, format!("Context error: {}", err))
                    .await;
            }
        }

        Ok(())
    }

    pub fn collect_diagnostics_sync(&self, root_path: &PathBuf) -> QLspResult<DiagnosticBundle> {
        self.set_root_path(root_path)?;

        //use cached crate graph if available
        let crate_path_graph = if let Some(cached) = self.get_cached_crate_path_graph(root_path) {
            dbg!("Using cached crate graph");
            cached
        } else {
            dbg!("Cannot find cached crate graph, creating a new one");

            let package_dir = find_file_manifest_root(&root_path).map_err(|e| QLspError::Internal(format!("Failed to find manifest root: {}", e)))?;

            let toml_path = get_package_manifest(&package_dir).map_err(|e| QLspError::Internal(format!("Failed to get manifest file: {}", e)))?;

            // Resolve the workspace from the toml file. It will download dependencies as
            // well.
            let workspace =
                resolve_workspace_from_toml(&toml_path).map_err(|e| QLspError::Internal(format!("Failed to resolve workspace: {}", e)))?;

            let crate_path_graph = resolve_crate_path_graph(&workspace, None);

            self.set_crate_path_graph_cache(root_path.clone(), crate_path_graph.clone());
            crate_path_graph
        };

        let mut interpreter = Interpreter::<SymFeltRef, _>::new(QExecContext::new());

        let result = interpreter.typecheck_lsp(crate_path_graph);

        match result {
            Ok((_typechecker, ctx)) => {
                eprintln!("typecheck_lsp success");

                if let Err(e) = self.set_ctx(ctx) {
                    eprintln!("[init warning] Failed to set ctx: {}", e);
                    let _ = self
                        .client
                        .log_message(tower_lsp::lsp_types::MessageType::ERROR, format!("cannot set context: {}", e));
                }

                Ok(DiagnosticBundle {
                    uri: None,
                    diagnostics: vec![],
                })
            }
            Err(err) => Ok(self.diagnostic_bundle_for_error(err)),
        }
    }

    fn diagnostic_bundle_for_error(&self, err: TypeCheckError) -> DiagnosticBundle {
        match err {
            TypeCheckError::Parse(desc) | TypeCheckError::TypeCheck(desc) => {
                let uri = desc
                    .file
                    .as_ref()
                    .and_then(|path| Url::from_file_path(path).ok())
                    .or_else(|| self.root_uri());

                let diagnostic = Diagnostic {
                    range: desc.text_range.map(to_lsp_range).unwrap_or_else(dummy_range),
                    severity: Some(DiagnosticSeverity::ERROR),
                    message: desc.message,
                    source: Some("psy-lsp".into()),
                    ..Default::default()
                };

                eprintln!("typecheck_lsp failed: uri = {:?}, message = {}", uri, diagnostic.message);
                DiagnosticBundle {
                    uri,
                    diagnostics: vec![diagnostic],
                }
            }
            TypeCheckError::Cycle(msg) | TypeCheckError::StoragePreprocess(msg) => {
                let uri = self.root_uri();
                let diagnostic = Diagnostic {
                    range: dummy_range(),
                    severity: Some(DiagnosticSeverity::ERROR),
                    message: msg,
                    source: Some("psy-lsp".into()),
                    ..Default::default()
                };
                DiagnosticBundle {
                    uri,
                    diagnostics: vec![diagnostic],
                }
            }
        }
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for QLspSimple {
    async fn initialize(&self, params: InitializeParams) -> TResult<InitializeResult> {
        let root_uri = params.root_uri.ok_or_else(|| {
            let msg = "Missing root_uri in InitializeParams".to_string();
            eprintln!("{msg}");
            TError::invalid_params(msg)
        })?;

        let root_path = root_uri.to_file_path().map_err(|_| {
            let msg = format!("Failed to convert root_uri {:?} to file path", root_uri);
            eprintln!("{msg}");
            TError::invalid_params(msg)
        })?;

        let _ = self.init_and_publish_diagnostics(&root_path).await;

        Ok(InitializeResult {
            capabilities: tower_lsp::lsp_types::ServerCapabilities {
                hover_provider: Some(tower_lsp::lsp_types::HoverProviderCapability::Simple(true)),
                document_formatting_provider: Some(OneOf::Left(true)),
                definition_provider: Some(OneOf::Left(true)),
                references_provider: Some(OneOf::Left(true)),
                text_document_sync: Some(TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
                    open_close: Some(true),
                    change: Some(TextDocumentSyncKind::INCREMENTAL), // Or FULL
                    will_save: Some(false),
                    will_save_wait_until: Some(false),
                    save: Some(TextDocumentSyncSaveOptions::Supported(true).into()),
                })),
                ..Default::default()
            },
            ..Default::default()
        })
    }
    async fn initialized(&self, _: InitializedParams) {
        dbg!("initialized!");
        if let Some(bundle) = self.get_last_diagnostics() {
            if let Some(uri) = bundle.uri {
                self.client.publish_diagnostics(uri, bundle.diagnostics, None).await;
            }
        }
    }

    async fn shutdown(&self) -> TResult<()> {
        dbg!("shutdown!");
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        dbg!(format!("did_open: {:?}", params));
        let uri = &params.text_document.uri;
        if let Some(path) = try_uri_to_path(uri) {
            self.set_document_text(&path, params.text_document.text);
        }

        self.maybe_publish_cached_diagnostics(uri).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = &params.text_document.uri;
        let Some(path) = try_uri_to_path(uri) else {
            return;
        };
        if params.content_changes.is_empty() {
            return;
        }
        let key = canonical_or_raw(&path);
        let mut docs = self.documents.write().unwrap_or_else(|poisoned| {
            self.documents.clear_poison();
            poisoned.into_inner()
        });
        if let Some(text) = docs.get_mut(&key) {
            apply_content_changes(text, params.content_changes);
        }
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        dbg!(format!("did_save: {:?}", params));
        let uri = &params.text_document.uri;

        let path = match try_uri_to_path(uri) {
            Some(p) => p,
            None => {
                eprintln!("{:?} to_file_path error", uri);
                return;
            }
        };

        if let Some(text) = params.text {
            self.set_document_text(&path, text);
        }

        let root_path = self.get_root_path();
        if root_path.as_os_str().is_empty() {
            return;
        }

        let canonical_path = canonical_or_raw(&path);
        let canonical_root = canonical_or_raw(&root_path);
        let is_dargo_toml = path.file_name().and_then(|name| name.to_str()) == Some("Dargo.toml");
        let is_psy = path.extension().and_then(|ext| ext.to_str()) == Some("psy");

        if is_dargo_toml {
            let package_dir = find_file_manifest_root(&root_path).ok();
            let belongs_to_workspace = canonical_path.starts_with(&canonical_root)
                || package_dir
                    .as_ref()
                    .is_some_and(|dir| canonical_path.starts_with(canonical_or_raw(dir)));
            if !belongs_to_workspace {
                return;
            }
            self.remove_crate_path_graph_cache(&root_path);
        } else {
            let known_file = self.is_ready() && self.get_ctx_read().program.file_resolver.resolve_id(&path).is_some();
            if !known_file {
                if !is_psy || !canonical_path.starts_with(&canonical_root) {
                    eprintln!("{:?} not found in file_resolver", uri);
                    return;
                }
                if find_file_manifest_root(&root_path).is_ok() {
                    self.remove_crate_path_graph_cache(&root_path);
                }
            }
        }

        dbg!("did_save prepare init: {:?}", &root_path);
        let _ = self.init_and_publish_diagnostics(&root_path).await;
        dbg!("did_save init Success");

        dbg!(format!("Saved file: {}", uri));
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        dbg!(format!("did_close: {:?}", params));
        if let Some(path) = try_uri_to_path(&params.text_document.uri) {
            self.remove_document_text(&path);
        }
    }

    async fn goto_definition(&self, params: GotoDefinitionParams) -> TResult<Option<GotoDefinitionResponse>> {
        if !self.is_ready() {
            return Ok(None);
        }

        let uri = &params.text_document_position_params.text_document.uri;

        let path = uri.to_file_path().map_err(|_| QLspError::UriToPathError(uri.to_string()))?;

        let file_id = self.resolve_file_id(&path)?;

        let position = Position {
            file_id,
            line: params.text_document_position_params.position.line as usize,
            column: params.text_document_position_params.position.character as usize,
        };
        dbg!(format!("goto position: {:?}", position));

        let ctx = self.get_ctx_read();

        let location = match ctx.position_to_location(position) {
            Some(loc) => loc,
            None => {
                dbg!("goto definition: failed to map position to location");
                return Ok(None);
            }
        };
        dbg!(format!("goto: source loc {:?}", location));

        let target_location = match ctx.goto_definition(location) {
            Some(target) => target,
            None => {
                dbg!("goto definition: target not found");
                return Ok(None);
            }
        };
        dbg!(format!("goto: target location {:?}", target_location));

        let target_text = ctx
            .program
            .file_resolver
            .resolve_content(&target_location.file_id)
            .ok_or_else(|| QLspError::Internal(format!("Cannot resolve file content for file_id: {:?}", target_location.file_id)))?;

        let range = span_to_range(&target_location, &target_text);

        let target_path = ctx
            .program
            .file_resolver
            .resolve_path(&target_location.file_id)
            .ok_or_else(|| QLspError::Internal("Cannot resolve path for target file_id".into()))?;

        let target_uri = if target_location.file_id == file_id || target_path == *path {
            uri.clone()
        } else {
            Url::from_file_path(target_path).map_err(|_| QLspError::InvalidUri("Invalid target file path".to_string()))?
        };
        Ok(Some(GotoDefinitionResponse::Scalar(Location { uri: target_uri, range })))
    }
    async fn references(&self, params: ReferenceParams) -> TResult<Option<Vec<Location>>> {
        if !self.is_ready() {
            return Ok(None);
        }
        let uri = &params.text_document_position.text_document.uri;

        let path = uri.to_file_path().map_err(|_| QLspError::UriToPathError(uri.to_string()))?;

        let file_id = self.resolve_file_id(&path)?;
        let position = Position {
            file_id,
            line: params.text_document_position.position.line as usize,
            column: params.text_document_position.position.character as usize,
        };

        let ctx = self.get_ctx_read();

        let location = ctx
            .position_to_location(position)
            .ok_or_else(|| QLspError::Internal("Cannot find location for position".to_string()))?;

        let include_declaration = params.context.include_declaration;
        let decl_location = ctx.goto_definition(location);
        let in_declaration = |r: &psy_ast::Location| {
            decl_location.is_some_and(|decl| r.file_id == decl.file_id && r.start >= decl.start && r.end <= decl.end)
        };
        let locations = match ctx.find_all_references(location, include_declaration, false) {
            Some(locs) => locs
                .into_iter()
                .filter(|r| include_declaration || !in_declaration(r))
                .collect::<Vec<_>>(),
            None => return Ok(None),
        };

        let resolved_locations = locations
            .iter()
            .filter_map(|loc| {
                let source = ctx.program.file_resolver.resolve_content(&loc.file_id)?;
                let target_path = ctx.program.file_resolver.resolve_path(&loc.file_id)?;
                let target_uri = if loc.file_id == file_id || target_path == *path {
                    uri.clone()
                } else {
                    Url::from_file_path(target_path).ok()?
                };
                let range = span_to_range(loc, &source);
                Some(Location { uri: target_uri, range })
            })
            .collect::<Vec<_>>();
        Ok(Some(resolved_locations))
    }

    async fn hover(&self, params: HoverParams) -> TResult<Option<Hover>> {
        if !self.is_ready() {
            return Ok(None);
        }
        let uri = &params.text_document_position_params.text_document.uri;
        let path = uri.to_file_path().map_err(|_| QLspError::UriToPathError(uri.to_string()))?;
        let file_id = self.resolve_file_id(&path)?;

        let position = Position {
            file_id,
            line: params.text_document_position_params.position.line as usize,
            column: params.text_document_position_params.position.character as usize,
        };

        let ctx = self.get_ctx_read();
        let location = ctx
            .position_to_location(position)
            .ok_or_else(|| QLspError::Internal("Failed to convert position to location".into()))?;

        let hover_text = ctx.hover(location);

        let hover = hover_text.map(|text| Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: format!("**Type**: `{}`", text),
            }),
            range: None,
        });

        Ok(hover)
    }

    async fn completion(&self, params: CompletionParams) -> TResult<Option<CompletionResponse>> {
        dbg!(&params);
        Ok(None)
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> TResult<Option<Vec<TextEdit>>> {
        if !self.is_ready() {
            return Ok(None);
        }
        let DocumentFormattingParams { text_document, .. } = params;

        let uri = &text_document.uri;
        let path = uri.to_file_path().map_err(|_| QLspError::UriToPathError(uri.to_string()))?;
        let open_text = self.get_document_text(&path);
        let mut ctx = self.get_ctx_write();

        let ctx_text = ctx
            .program
            .file_resolver
            .resolve_path_content(&path)
            .ok_or_else(|| QLspError::Internal(format!("Cannot resolve file content for path: {:?}", path)))?;

        if let Some(live_text) = open_text.as_deref() {
            if live_text != ctx_text.as_ref() {
                return Ok(None);
            }
        }

        let formatted = ctx
            .format_file(&path)
            .map_err(|e| QLspError::Internal(format!("format_file failed: {}", e)))?;

        let text_edit = TextEdit {
            range: Range {
                start: tower_lsp::lsp_types::Position { line: 0, character: 0 },
                end: end_position(&ctx_text),
            },
            new_text: formatted,
        };

        Ok(Some(vec![text_edit]))
    }
    //rename
    async fn rename(&self, params: tower_lsp::lsp_types::RenameParams) -> TResult<Option<tower_lsp::lsp_types::WorkspaceEdit>> {
        dbg!(&params);
        Ok(None)
    }

    async fn did_change_configuration(&self, _: DidChangeConfigurationParams) {
        dbg!("configuration changed!");
    }

    async fn did_change_workspace_folders(&self, _: DidChangeWorkspaceFoldersParams) {
        dbg!("workspace folders changed!");
    }
    async fn did_change_watched_files(&self, _: DidChangeWatchedFilesParams) {
        dbg!("watched files have changed!");
    }
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn apply_content_changes(text: &mut String, changes: Vec<TextDocumentContentChangeEvent>) {
    for change in changes {
        if let Some(range) = change.range {
            let start = position_to_byte_offset(text, range.start);
            let end = position_to_byte_offset(text, range.end).max(start);
            text.replace_range(start..end, &change.text);
        } else {
            *text = change.text;
        }
    }
}

pub fn try_uri_to_path(uri: &Url) -> Option<PathBuf> {
    match uri.to_file_path() {
        Ok(p) => Some(p),
        Err(_) => {
            dbg!(format!("{:?} to_file_path error", uri));
            None
        }
    }
}

/// `TextPosition` → LSP `Position`
fn to_lsp_position(pos: TextPosition) -> tower_lsp::lsp_types::Position {
    tower_lsp::lsp_types::Position {
        line: pos.line,
        character: pos.character,
    }
}

/// `TextRange` → LSP `Range`
fn to_lsp_range(range: TextRange) -> Range {
    Range {
        start: to_lsp_position(range.start),
        end: to_lsp_position(range.end),
    }
}
/// Dummy range: typically used for unknown or fallback diagnostic positions.
pub fn dummy_range() -> Range {
    Range {
        start: tower_lsp::lsp_types::Position { line: 0, character: 0 },
        end: tower_lsp::lsp_types::Position { line: 0, character: 1 },
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use futures::StreamExt as _;
    use psy_ast::{Program, TextPosition, TextRange};
    use psy_common::Graph;
    use psy_sema::{TypeCheckError, TypeCheckerErrorDescriptor, TypeCheckerVisitorContext};
    use psy_vm::dpn::ops::{exec_context::QExecContext, sym_felt::SymFeltRef};
    use serial_test::serial;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tower_lsp::lsp_types::{
        CompletionParams, Diagnostic, DiagnosticSeverity, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
        DidOpenTextDocumentParams, DidSaveTextDocumentParams, DocumentFormattingParams, FormattingOptions,
        GotoDefinitionParams, HoverContents, HoverParams, InitializeParams, InitializedParams, MarkupKind,
        OneOf, PartialResultParams, Range, ReferenceContext, ReferenceParams, RenameParams,
        TextDocumentContentChangeEvent, TextDocumentIdentifier, TextDocumentItem, TextDocumentPositionParams,
        TextDocumentSyncCapability, TextDocumentSyncKind, TextDocumentSyncSaveOptions, Url,
        VersionedTextDocumentIdentifier, WorkDoneProgressParams,
    };
    use tower_lsp::{LanguageServer, LspService, Server};

    use super::{
        apply_content_changes, dummy_range, to_lsp_position, to_lsp_range, try_uri_to_path, DiagnosticBundle,
        QLspSimple,
    };

    #[test]
    fn uri_conversion_accepts_file_urls_and_rejects_non_file_urls() {
        let file = Url::from_file_path("/tmp/example.psy").unwrap();
        assert_eq!(try_uri_to_path(&file).unwrap().to_str(), Some("/tmp/example.psy"));
        let https = Url::parse("https://example.com/example.psy").unwrap();
        assert!(try_uri_to_path(&https).is_none());
    }

    #[test]
    fn lsp_position_and_range_conversion_preserve_coordinates() {
        let position = to_lsp_position(TextPosition { line: 3, character: 7 });
        assert_eq!(position.line, 3);
        assert_eq!(position.character, 7);

        let range = to_lsp_range(TextRange {
            start: TextPosition { line: 1, character: 2 },
            end: TextPosition { line: 4, character: 5 },
        });
        assert_eq!(range.start.line, 1);
        assert_eq!(range.start.character, 2);
        assert_eq!(range.end.line, 4);
        assert_eq!(range.end.character, 5);
    }

    #[test]
    fn dummy_range_is_a_single_character_at_document_start() {
        let range = dummy_range();
        assert_eq!(range.start.line, 0);
        assert_eq!(range.start.character, 0);
        assert_eq!(range.end.line, 0);
        assert_eq!(range.end.character, 1);
    }

    #[test]
    fn client_accessor_returns_the_lsp_client_handle() {
        let (service, _socket) = LspService::new(QLspSimple::new);
        let _client: &tower_lsp::Client = service.inner().client();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn drained_backend_runs_the_socket_draining_task() {
        let service = drained_backend();
        // Give the spawned drain task a chance to poll the socket once.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        drop(service);
    }

    #[test]
    #[serial]
    fn collect_diagnostics_sync_fails_without_a_manifest() {
        let (service, _) = quiet_backend();
        let server = service.inner();
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = dir.path().canonicalize().expect("canonicalize root");
        let err = match server.collect_diagnostics_sync(&root) {
            Ok(_) => panic!("a manifest-less directory must fail diagnostics collection"),
            Err(err) => err,
        };
        assert!(format!("{err:?}").contains("manifest root"), "unexpected error: {err:?}");
    }

    #[test]
    #[serial]
    fn collect_diagnostics_sync_fails_on_an_unparseable_manifest() {
        let (service, _) = quiet_backend();
        let server = service.inner();
        let dir = tempfile::tempdir().expect("create temp dir");
        std::fs::write(dir.path().join("Dargo.toml"), "[package\nthis is not toml").expect("write broken manifest");
        let root = dir.path().canonicalize().expect("canonicalize root");
        let err = match server.collect_diagnostics_sync(&root) {
            Ok(_) => panic!("a broken manifest must fail diagnostics collection"),
            Err(err) => err,
        };
        assert!(format!("{err:?}").contains("resolve workspace"), "unexpected error: {err:?}");
    }

    /// Builds a backend without spawning the client-socket drain task. Only
    /// suitable for tests that never trigger client notifications.
    fn quiet_backend() -> (LspService<QLspSimple>, ()) {
        let (service, _socket) = LspService::new(QLspSimple::new);
        (service, ())
    }

    /// Builds a backend whose client socket is continuously drained in the
    /// background, so `publish_diagnostics` / `log_message` calls never block.
    fn drained_backend() -> LspService<QLspSimple> {
        let (service, socket) = LspService::new(QLspSimple::new);
        tokio::spawn(async move {
            let mut socket = socket;
            while socket.next().await.is_some() {}
        });
        service
    }

    /// Writes `main.psy` into a fresh temp dir and returns the canonicalized
    /// dir and file paths (canonicalization matches `format_file`'s behavior).
    fn write_psy_workspace(source: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().expect("create temp dir");
        let file = dir.path().join("app.psy");
        std::fs::write(&file, source).expect("write app.psy");
        let file = file.canonicalize().expect("canonicalize main.psy");
        let root = dir.path().canonicalize().expect("canonicalize root");
        (dir, root, file)
    }

    fn entry_graph(file: &PathBuf) -> Graph<PathBuf> {
        let mut graph = Graph::new();
        graph.add_node(file.clone());
        graph
    }

    const VALID_MAIN: &str = "fn main(q: Felt) -> Felt {\n    return q;\n}\n";

    /// Cursor position (0-based line, character) of the first `needle` on the
    /// given line. Sources in these tests are ASCII, so byte == character.
    fn position_at(source: &str, line: u32, needle: char) -> tower_lsp::lsp_types::Position {
        let text_line = source.lines().nth(line as usize).unwrap_or_else(|| panic!("line {line} missing"));
        let character = text_line.find(needle).unwrap_or_else(|| panic!("{needle:?} missing on line {line}")) as u32;
        tower_lsp::lsp_types::Position { line, character }
    }

    fn text_document(uri: &Url) -> TextDocumentIdentifier {
        TextDocumentIdentifier { uri: uri.clone() }
    }

    fn position_params(uri: &Url, position: tower_lsp::lsp_types::Position) -> TextDocumentPositionParams {
        TextDocumentPositionParams { text_document: text_document(uri), position }
    }

    #[test]
    fn state_helpers_manage_root_path_graph_and_diagnostics_caches() {
        let (service, _) = quiet_backend();
        let server = service.inner();

        assert_eq!(server.get_root_path(), PathBuf::new());
        assert!(server.root_uri().is_none());
        assert!(server.resolve_file_id(&PathBuf::from("/nowhere/main.psy")).is_err());

        let root = PathBuf::from("/tmp/psy-lsp-state-test");
        server.set_root_path(&root).expect("set root path");
        assert_eq!(server.get_root_path(), root);
        assert!(server.root_uri().is_some());

        server.set_ctx(TypeCheckerVisitorContext::<SymFeltRef, QExecContext>::new(Program::new())).expect("set ctx");
        assert!(!server.is_ready());

        let entry = PathBuf::from("/tmp/psy-lsp-state-test/main.psy");
        server.set_crate_path_graph_cache(entry.clone(), entry_graph(&entry));
        let cached = server.get_cached_crate_path_graph(&entry).expect("cached graph");
        assert!(cached.contains_node(&entry));
        assert!(server.get_cached_crate_path_graph(&PathBuf::from("/tmp/other.psy")).is_none());

        server.remove_crate_path_graph_cache(&entry);
        assert!(server.get_cached_crate_path_graph(&entry).is_none());
        server.set_crate_path_graph_cache(entry.clone(), entry_graph(&entry));
        server.clear_all_crate_path_graph_cache();
        assert!(server.get_cached_crate_path_graph(&entry).is_none());

        let bundle = DiagnosticBundle {
            uri: Some(Url::from_file_path(&entry).unwrap()),
            diagnostics: vec![Diagnostic {
                range: dummy_range(),
                severity: Some(DiagnosticSeverity::ERROR),
                message: "boom".to_string(),
                source: Some("psy-lsp".to_string()),
                ..Default::default()
            }],
        };
        assert!(server.get_last_diagnostics().is_none());
        server.set_last_diagnostics(bundle);
        assert!(server.get_last_diagnostics().expect("cached bundle").diagnostics.len() == 1);
        server.clear_last_diagnostics();
        assert!(server.get_last_diagnostics().is_none());
    }

    #[tokio::test]
    async fn lifecycle_notifications_and_stub_handlers_are_noops() {
        let service = drained_backend();
        let server = service.inner();
        let uri = Url::from_file_path("/tmp/psy-lsp-lifecycle/example.psy").unwrap();

        server.initialized(InitializedParams {}).await;
        server.did_change(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 1 },
            content_changes: vec![],
        })
        .await;
        server.did_close(DidCloseTextDocumentParams { text_document: text_document(&uri) }).await;
        server.did_change_configuration(tower_lsp::lsp_types::DidChangeConfigurationParams {
            settings: serde_json::json!({}),
        })
        .await;
        server.did_change_workspace_folders(Default::default()).await;
        server.did_change_watched_files(tower_lsp::lsp_types::DidChangeWatchedFilesParams { changes: vec![] }).await;

        // A non-file URI cannot be saved, so `did_save` bails out early.
        let https = Url::parse("https://example.com/example.psy").unwrap();
        server.did_save(DidSaveTextDocumentParams { text_document: text_document(&https), text: None }).await;

        // Without an opened document there is nothing to re-publish.
        server.did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "psy".to_string(),
                version: 1,
                text: String::new(),
            },
        })
        .await;

        // Completion and rename are not implemented yet.
        let completion = server
            .completion(CompletionParams {
                text_document_position: position_params(&uri, tower_lsp::lsp_types::Position { line: 0, character: 0 }),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
                context: None,
            })
            .await;
        assert!(completion.expect("completion").is_none());

        let rename = server
            .rename(RenameParams {
                text_document_position: position_params(&uri, tower_lsp::lsp_types::Position { line: 0, character: 0 }),
                new_name: "renamed".to_string(),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await;
        assert!(rename.expect("rename").is_none());

        // Before the first successful typecheck every language feature degrades to `None`.
        assert!(!server.is_ready());
        assert!(server.goto_definition(GotoDefinitionParams {
            text_document_position_params: position_params(&uri, tower_lsp::lsp_types::Position { line: 0, character: 0 }),
            work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            partial_result_params: PartialResultParams { partial_result_token: None },
        })
        .await
        .expect("goto not ready")
        .is_none());
        assert!(server
            .hover(HoverParams {
                text_document_position_params: position_params(&uri, tower_lsp::lsp_types::Position { line: 0, character: 0 }),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await
            .expect("hover not ready")
            .is_none());
        assert!(server
            .references(ReferenceParams {
                text_document_position: position_params(&uri, tower_lsp::lsp_types::Position { line: 0, character: 0 }),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
                context: ReferenceContext { include_declaration: true },
            })
            .await
            .expect("references not ready")
            .is_none());
        assert!(server
            .formatting(DocumentFormattingParams {
                text_document: text_document(&uri),
                options: FormattingOptions::default(),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await
            .expect("formatting not ready")
            .is_none());

        server.shutdown().await.expect("shutdown");
    }

    #[tokio::test]
    async fn did_open_republishes_cached_diagnostics_for_the_same_document_only() {
        let service = drained_backend();
        let server = service.inner();
        let uri = Url::from_file_path("/tmp/psy-lsp-open/a.psy").unwrap();
        let other_uri = Url::from_file_path("/tmp/psy-lsp-open/b.psy").unwrap();

        server.did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "psy".to_string(),
                version: 1,
                text: String::new(),
            },
        })
        .await;
        assert!(server.get_last_diagnostics().is_none());

        // A cached bundle without a URI never re-publishes.
        server.set_last_diagnostics(DiagnosticBundle { uri: None, diagnostics: vec![] });
        server.maybe_publish_cached_diagnostics(&uri).await;

        server.set_last_diagnostics(DiagnosticBundle {
            uri: Some(uri.clone()),
            diagnostics: vec![Diagnostic {
                range: dummy_range(),
                severity: Some(DiagnosticSeverity::ERROR),
                message: "stale".to_string(),
                source: Some("psy-lsp".to_string()),
                ..Default::default()
            }],
        });

        // Opening a different document must not touch the cached bundle.
        server.did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: other_uri,
                language_id: "psy".to_string(),
                version: 1,
                text: String::new(),
            },
        })
        .await;
        assert_eq!(server.get_last_diagnostics().expect("still cached").uri, Some(uri.clone()));

        // Re-opening the cached document re-publishes and keeps the cache.
        server.did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "psy".to_string(),
                version: 2,
                text: String::new(),
            },
        })
        .await;
        assert_eq!(server.get_last_diagnostics().expect("still cached after open").uri, Some(uri));

        // Clearing drops the cache entirely.
        server.clear_cached_diagnostics().await;
        assert!(server.get_last_diagnostics().is_none());
    }

    #[test]
    #[serial]
    fn storage_map_arity_reports_field_and_recovers() {
        let (service, _) = quiet_backend();
        let server = service.inner();
        let (_dir, root, file) = write_psy_workspace("fn main() {}");
        server.set_crate_path_graph_cache(root.clone(), entry_graph(&file));
        for name in ["Map", "NamespacedMap"] {
            for (args, count) in [("", 0), ("<Felt>", 1), ("<Felt, Felt, Felt, Felt>", 4)] {
                std::fs::write(&file, format!("#[derive(Storage)]\nstruct Bad {{\n    x: {name}{args},\n}}\nfn main() {{}}")).unwrap();
                let bundle = server.collect_diagnostics_sync(&root).unwrap();
                assert_eq!(bundle.uri, Some(Url::from_file_path(&file).unwrap()));
                assert_eq!(bundle.diagnostics.len(), 1);
                let diagnostic = &bundle.diagnostics[0];
                assert_eq!(diagnostic.range.start, tower_lsp::lsp_types::Position::new(2, 7));
                assert_eq!(diagnostic.message, format!("Expected 3 generic parameters for {name}, but found {count}."));
            }
        }
        std::fs::write(&file, "fn main() {}").unwrap();
        assert!(server.collect_diagnostics_sync(&root).unwrap().diagnostics.is_empty());
    }

    #[test]
    #[serial]
    fn collect_diagnostics_sync_bundles_parse_and_type_errors() {
        let (service, _) = quiet_backend();
        let server = service.inner();
        let (dir, root, file) = write_psy_workspace("fn main( {\n}\n");
        server.set_crate_path_graph_cache(root.clone(), entry_graph(&file));

        let bundle = server.collect_diagnostics_sync(&root).expect("parse error bundle");
        let uri = Url::from_file_path(&file).unwrap();
        assert_eq!(bundle.uri, Some(uri.clone()));
        assert_eq!(bundle.diagnostics.len(), 1);
        let diagnostic = &bundle.diagnostics[0];
        assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(diagnostic.source.as_deref(), Some("psy-lsp"));
        assert!(!diagnostic.message.is_empty());
        // The failed typecheck must not have produced a usable context.
        assert!(!server.is_ready());

        // A semantically invalid (but parseable) file yields a type-check diagnostic.
        std::fs::write(&file, "fn main() -> Felt {\n    let x: Felt = 1;\n    x = 2;\n    return x;\n}\n").unwrap();
        let bundle = server.collect_diagnostics_sync(&root).expect("type error bundle");
        assert_eq!(bundle.uri, Some(uri));
        assert_eq!(bundle.diagnostics.len(), 1);
        assert!(bundle.diagnostics[0].message.contains('x'), "unexpected message: {}", bundle.diagnostics[0].message);
        assert!(!server.is_ready());

        // Without a cached crate graph the manifest lookup must fail.
        let orphan_dir = tempfile::tempdir().unwrap();
        let orphan_root = orphan_dir.path().canonicalize().unwrap();
        assert!(server.collect_diagnostics_sync(&orphan_root).is_err());

        drop(dir);
    }

    #[tokio::test]
    #[serial]
    async fn initialize_typechecks_the_workspace_and_drives_the_diagnostics_lifecycle() {
        let service = drained_backend();
        let server = service.inner();
        let (dir, root, file) = write_psy_workspace(VALID_MAIN);
        let uri = Url::from_file_path(&file).unwrap();
        server.set_crate_path_graph_cache(root.clone(), entry_graph(&file));

        // A missing or remote root URI is rejected before any work happens.
        let missing = server.initialize(InitializeParams::default()).await;
        assert!(missing.is_err());
        let remote = server
            .initialize(InitializeParams {
                root_uri: Some(Url::parse("https://example.com/").unwrap()),
                ..Default::default()
            })
            .await;
        assert!(remote.is_err());

        let result = server
            .initialize(InitializeParams {
                root_uri: Some(Url::from_file_path(&root).unwrap()),
                ..Default::default()
            })
            .await
            .expect("initialize succeeds");
        assert!(server.is_ready());
        assert_eq!(server.get_root_path(), root);

        let capabilities = result.capabilities;
        assert_eq!(capabilities.hover_provider, Some(tower_lsp::lsp_types::HoverProviderCapability::Simple(true)));
        assert_eq!(capabilities.definition_provider, Some(OneOf::Left(true)));
        assert_eq!(capabilities.references_provider, Some(OneOf::Left(true)));
        assert_eq!(capabilities.document_formatting_provider, Some(OneOf::Left(true)));
        match capabilities.text_document_sync {
            Some(TextDocumentSyncCapability::Options(options)) => {
                assert_eq!(options.open_close, Some(true));
                assert_eq!(options.change, Some(TextDocumentSyncKind::INCREMENTAL));
                assert_eq!(options.save, Some(TextDocumentSyncSaveOptions::Supported(true)));
            }
            other => panic!("unexpected text document sync capability: {other:?}"),
        }

        // A parse error publishes a diagnostic and remembers it.
        std::fs::write(&file, "fn main( {\n}\n").unwrap();
        server.init_and_publish_diagnostics(&root).await.expect("publish parse error");
        let bundle = server.get_last_diagnostics().expect("cached parse-error bundle");
        assert_eq!(bundle.uri, Some(uri.clone()));
        assert_eq!(bundle.diagnostics.len(), 1);

        // A failing recompile (no manifest) clears the previous diagnostics and logs to the client.
        let orphan_dir = tempfile::tempdir().unwrap();
        let orphan_root = orphan_dir.path().canonicalize().unwrap();
        server.init_and_publish_diagnostics(&orphan_root).await.expect("failure is reported, not propagated");
        assert!(server.get_last_diagnostics().is_none());

        // A successful recompile yields an empty bundle without a URI.
        std::fs::write(&file, VALID_MAIN).unwrap();
        server.init_and_publish_diagnostics(&root).await.expect("publish valid workspace");
        assert!(server.get_last_diagnostics().is_none());
        assert!(server.is_ready());

        drop(dir);
    }

    #[tokio::test]
    #[serial]
    async fn did_save_recompiles_only_known_documents() {
        let service = drained_backend();
        let server = service.inner();
        let (dir, root, file) = write_psy_workspace(VALID_MAIN);
        server.set_crate_path_graph_cache(root.clone(), entry_graph(&file));
        server.collect_diagnostics_sync(&root).expect("initial diagnostics");
        assert!(server.is_ready());

        // Non-file URIs bail out immediately.
        let https = Url::parse("https://example.com/main.psy").unwrap();
        server.did_save(DidSaveTextDocumentParams { text_document: text_document(&https), text: None }).await;

        // A file the workspace never resolved is skipped.
        let unknown = Url::from_file_path(root.join("other.psy")).unwrap();
        server.did_save(DidSaveTextDocumentParams { text_document: text_document(&unknown), text: None }).await;
        assert!(server.get_last_diagnostics().is_none());

        // Saving a known document recompiles the workspace.
        let uri = Url::from_file_path(&file).unwrap();
        server.did_save(DidSaveTextDocumentParams { text_document: text_document(&uri), text: None }).await;
        assert!(server.is_ready());

        drop(dir);
    }

    #[tokio::test]
    #[serial]
    async fn goto_hover_references_and_formatting_answer_real_positions() {
        let service = drained_backend();
        let server = service.inner();
        let (dir, root, file) = write_psy_workspace(VALID_MAIN);
        let uri = Url::from_file_path(&file).unwrap();
        server.set_crate_path_graph_cache(root.clone(), entry_graph(&file));
        server.collect_diagnostics_sync(&root).expect("diagnostics");
        assert!(server.is_ready());

        let usage = position_at(VALID_MAIN, 1, 'q');

        // Non-file URIs and unregistered files are hard errors.
        let https = Url::parse("https://example.com/main.psy").unwrap();
        assert!(server
            .goto_definition(GotoDefinitionParams {
                text_document_position_params: position_params(&https, usage),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
            })
            .await
            .is_err());
        assert!(server
            .hover(HoverParams {
                text_document_position_params: position_params(&https, usage),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await
            .is_err());
        assert!(server
            .references(ReferenceParams {
                text_document_position: position_params(&https, usage),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
                context: ReferenceContext { include_declaration: true },
            })
            .await
            .is_err());
        let unknown = Url::from_file_path(root.join("missing.psy")).unwrap();
        assert!(server
            .goto_definition(GotoDefinitionParams {
                text_document_position_params: position_params(&unknown, usage),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
            })
            .await
            .is_err());
        assert!(server
            .formatting(DocumentFormattingParams {
                text_document: text_document(&unknown),
                options: FormattingOptions::default(),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await
            .is_err());

        // Positions that are not identifiers resolve to nothing.
        let whitespace = tower_lsp::lsp_types::Position { line: 2, character: 0 };
        assert!(server
            .goto_definition(GotoDefinitionParams {
                text_document_position_params: position_params(&uri, whitespace),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
            })
            .await
            .expect("goto whitespace")
            .is_none());
        assert!(server
            .hover(HoverParams {
                text_document_position_params: position_params(&uri, whitespace),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await
            .expect("hover whitespace")
            .is_none());
        assert!(server
            .references(ReferenceParams {
                text_document_position: position_params(&uri, whitespace),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
                context: ReferenceContext { include_declaration: true },
            })
            .await
            .expect("references whitespace")
            .is_none());

        // Jumping from the usage of `q` lands on the parameter declaration.
        let response = server
            .goto_definition(GotoDefinitionParams {
                text_document_position_params: position_params(&uri, usage),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
            })
            .await
            .expect("goto definition")
            .expect("definition found");
        match response {
            tower_lsp::lsp_types::GotoDefinitionResponse::Scalar(location) => {
                assert_eq!(location.uri, uri);
                assert_eq!(location.range.start, position_at(VALID_MAIN, 0, 'q'));
            }
            other => panic!("unexpected goto definition response: {other:?}"),
        }

        // Hovering the usage reports the variable and its type.
        let hover = server
            .hover(HoverParams {
                text_document_position_params: position_params(&uri, usage),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await
            .expect("hover")
            .expect("hover text");
        match hover.contents {
            HoverContents::Markup(markup) => {
                assert_eq!(markup.kind, MarkupKind::Markdown);
                assert!(markup.value.contains('q'), "unexpected hover text: {}", markup.value);
            }
            other => panic!("unexpected hover contents: {other:?}"),
        }

        let references = server
            .references(ReferenceParams {
                text_document_position: position_params(&uri, usage),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
                context: ReferenceContext { include_declaration: true },
            })
            .await
            .expect("references")
            .expect("reference list");
        assert!(!references.is_empty());
        assert!(references.iter().all(|location| location.uri == uri));
        assert!(references
            .iter()
            .any(|location| location.range.start == position_at(VALID_MAIN, 0, 'q')));
        assert!(references
            .iter()
            .any(|location| location.range.start == usage));

        // Formatting replaces the whole document.
        let edits = server
            .formatting(DocumentFormattingParams {
                text_document: text_document(&uri),
                options: FormattingOptions::default(),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await
            .expect("formatting")
            .expect("format edits");
        assert_eq!(edits.len(), 1);
        assert!(edits[0].new_text.contains("fn main"), "unexpected format output: {}", edits[0].new_text);
        assert_eq!(edits[0].range.start, tower_lsp::lsp_types::Position { line: 0, character: 0 });

        drop(dir);
    }

    /// A source exercising the formatter shapes VALID_MAIN lacks: module-path
    /// generic types, assert statements, bare `return;`, checkpoint-stats
    /// intrinsics, and turbofish method calls.
    #[tokio::test]
    #[serial]
    async fn formatting_renders_intrinsics_bare_returns_and_turbofish() {
        let rich = "\

pub mod m {
    pub struct H<T> { pub v: T }
    pub fn g<T>(x: T) -> Felt { return 1; }
}

pub struct Host { pub x: Felt }

impl Host {
    pub fn set<S>(self: Self, v: S) -> Felt { return 1; }
    pub fn done(self: Self) { return; }
}

fn take(x: m::H<Felt>) -> Felt {
    assert(x.v > 0);
    let h = Host { x: 1 };
    let r = h.set::<u32>(2u32);
    h.done();
    return r;
}

fn main(q: Felt) -> Felt {
    let v = take(m::H { v: q });
    return v;
}
";
        let service = drained_backend();
        let server = service.inner();
        let (dir, root, file) = write_psy_workspace(rich);
        let uri = Url::from_file_path(&file).unwrap();
        server.set_crate_path_graph_cache(root.clone(), entry_graph(&file));
        server.collect_diagnostics_sync(&root).expect("rich source must typecheck");
        assert!(server.is_ready());

        let edits = server
            .formatting(DocumentFormattingParams {
                text_document: text_document(&uri),
                options: FormattingOptions::default(),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await
            .expect("formatting")
            .expect("edits");
        let text = &edits[0].new_text;
        for marker in ["assert(", "return;", "h.set::<u32>("] {
            assert!(text.contains(marker), "formatted output lacks {marker:?}:\n{text}");
        }

        drop(dir);
    }

    /// Hover and navigation across the module and type reference arms: the
    /// module declaration name, a struct declaration name, and a struct
    /// literal path segment all resolve to their own hover shapes.
    #[tokio::test]
    #[serial]
    async fn hover_answers_module_and_type_references() {
        let source = "pub mod inner {\n    pub struct H { pub v: Felt }\n}\nuse inner::H;\n\nfn main(q: Felt) -> Felt {\n    let h = inner::H { v: q };\n    return h.v;\n}\n";
        let service = drained_backend();
        let server = service.inner();
        let (dir, root, file) = write_psy_workspace(source);
        let uri = Url::from_file_path(&file).unwrap();
        server.set_crate_path_graph_cache(root.clone(), entry_graph(&file));
        server.collect_diagnostics_sync(&root).expect("module fixture must typecheck");
        assert!(server.is_ready());

        let hover = |line: u32, needle: char| {
            let position = position_at(source, line, needle);
            let server = &server;
            let uri = uri.clone();
            async move {
                server
                    .hover(HoverParams {
                        text_document_position_params: position_params(&uri, position),
                        work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                    })
                    .await
                    .expect("hover request")
                    .expect("hover text")
            }
        };

        // The module declaration name reports `mod inner`.
        let module_hover = hover(3, 'i').await;
        match &module_hover.contents {
            HoverContents::Markup(markup) => {
                assert!(markup.value.contains("mod inner"), "module hover: {}", markup.value);
            }
            other => panic!("unexpected module hover contents: {other:?}"),
        }

        // The struct declaration name and the struct-literal path segment both
        // report the type.
        for line in [1, 6] {
            let type_hover = hover(line, 'H').await;
            match &type_hover.contents {
                HoverContents::Markup(markup) => {
                    assert!(markup.value.contains("struct H"), "type hover on line {line}: {}", markup.value);
                }
                other => panic!("unexpected type hover contents: {other:?}"),
            }
        }

        // Navigation from the struct-literal segment lands on the declaration.
        let definition = server
            .goto_definition(GotoDefinitionParams {
                text_document_position_params: position_params(&uri, position_at(source, 6, 'H')),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
            })
            .await
            .expect("goto definition")
            .expect("definition found");
        match definition {
            tower_lsp::lsp_types::GotoDefinitionResponse::Scalar(location) => {
                assert_eq!(location.uri, uri);
                // The type's recorded location starts at its `pub` keyword.
                assert_eq!(location.range.start.line, 1);
            }
            other => panic!("unexpected goto definition response: {other:?}"),
        }

        // References from the module name include the declaration itself.
        let references = server
            .references(ReferenceParams {
                text_document_position: position_params(&uri, position_at(source, 3, 'i')),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
                context: ReferenceContext { include_declaration: true },
            })
            .await
            .expect("references")
            .expect("reference list");
        assert!(!references.is_empty());
        assert!(references.iter().all(|location| location.uri == uri));

        drop(dir);
    }

    #[tokio::test]
    #[serial]
    async fn non_file_format_uris_are_errors() {
        let service = drained_backend();
        let server = service.inner();
        let (dir, root, file) = write_psy_workspace(VALID_MAIN);
        server.set_crate_path_graph_cache(root.clone(), entry_graph(&file));
        server.collect_diagnostics_sync(&root).expect("initial diagnostics");
        assert!(server.is_ready());

        // A non-file URI cannot be formatted because it has no path.
        let https = Url::parse("https://example.com/main.psy").unwrap();
        assert!(server
            .formatting(DocumentFormattingParams {
                text_document: text_document(&https),
                options: FormattingOptions::default(),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await
            .is_err());

        drop(dir);
    }

    #[test]
    #[should_panic(expected = "missing")]
    fn position_at_panics_on_missing_line_or_needle() {
        let _ = position_at(VALID_MAIN, 0, 'Z');
        let _ = position_at(VALID_MAIN, 99, 'q');
    }

    async fn write_lsp_message(writer: &mut (impl tokio::io::AsyncWrite + Unpin), value: &serde_json::Value) {
        let body = serde_json::to_vec(value).expect("serialize lsp message");
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        writer.write_all(header.as_bytes()).await.expect("write header");
        writer.write_all(&body).await.expect("write body");
        writer.flush().await.expect("flush message");
    }

    async fn read_lsp_message(reader: &mut (impl tokio::io::AsyncRead + Unpin)) -> serde_json::Value {
        let mut header_bytes = Vec::new();
        loop {
            let mut b = [0u8; 1];
            reader.read_exact(&mut b).await.expect("read header byte");
            header_bytes.push(b[0]);
            if header_bytes.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let header = std::str::from_utf8(&header_bytes).expect("utf8 header");
        let len: usize = header
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length:"))
            .expect("Content-Length header")
            .trim()
            .parse()
            .expect("parse Content-Length");
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body).await.expect("read body");
        serde_json::from_slice(&body).expect("parse lsp json")
    }

    async fn read_diagnostics_until_count(
        reader: &mut (impl tokio::io::AsyncRead + Unpin),
        expected: usize,
    ) -> Vec<(Url, Vec<Diagnostic>)> {
        let mut found = Vec::new();
        while found.len() < expected {
            let msg = tokio::time::timeout(std::time::Duration::from_secs(5), read_lsp_message(reader))
                .await
                .expect("timed out waiting for publishDiagnostics");
            if msg.get("method").and_then(|v| v.as_str()) == Some("textDocument/publishDiagnostics") {
                let params = msg.get("params").expect("publishDiagnostics params");
                let uri = Url::parse(params.get("uri").and_then(|v| v.as_str()).expect("uri")).expect("valid uri");
                let diagnostics: Vec<Diagnostic> =
                    serde_json::from_value(params.get("diagnostics").cloned().expect("diagnostics")).expect("parse diagnostics");
                found.push((uri, diagnostics));
            }
        }
        found
    }

    fn write_dargo_workspace(main_source: &str, helper_source: Option<&str>) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = dir.path().canonicalize().expect("canonicalize root").join("lsp_probe");
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir).expect("create src dir");
        std::fs::write(
            root.join("Dargo.toml"),
            "[package]\nname = \"lsp_probe\"\nversion = \"0.1.0\"\ntype = \"bin\"\ndescription = \"probe\"\nauthor = \"psy\"\n",
        )
        .expect("write Dargo.toml");
        let main_file = src_dir.join("main.psy");
        std::fs::write(&main_file, main_source).expect("write main.psy");
        if let Some(helper) = helper_source {
            std::fs::write(src_dir.join("helper.psy"), helper).expect("write helper.psy");
        }
        (dir, root, main_file.canonicalize().expect("canonicalize main.psy"))
    }

    fn write_two_package_workspace(
        app_main: &str,
        lib_source: &str,
    ) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = dir.path().canonicalize().expect("canonicalize root");
        let app_dir = root.join("app");
        let lib_dir = root.join("helper_pkg");
        std::fs::create_dir_all(app_dir.join("src")).expect("create app src");
        std::fs::create_dir_all(lib_dir.join("src")).expect("create lib src");
        std::fs::write(
            app_dir.join("Dargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\ntype = \"bin\"\ndescription = \"app\"\nauthor = \"psy\"\n\n[dependencies]\nhelper_pkg = { path = \"../helper_pkg\" }\n",
        )
        .expect("write app Dargo.toml");
        std::fs::write(
            lib_dir.join("Dargo.toml"),
            "[package]\nname = \"helper_pkg\"\nversion = \"0.1.0\"\ntype = \"lib\"\ndescription = \"helper\"\nauthor = \"psy\"\n",
        )
        .expect("write lib Dargo.toml");
        let main_file = app_dir.join("src/main.psy");
        let lib_file = lib_dir.join("src/lib.psy");
        std::fs::write(&main_file, app_main).expect("write app main.psy");
        std::fs::write(&lib_file, lib_source).expect("write lib lib.psy");
        (
            dir,
            app_dir,
            main_file.canonicalize().expect("canonicalize app main.psy"),
            lib_file.canonicalize().expect("canonicalize lib lib.psy"),
        )
    }

    #[tokio::test]
    #[serial]
    async fn cross_file_goto_definition_and_references_use_target_uri_and_content() {
        let app_source = "\
use helper_pkg::HelperData;

fn main(x: Felt) -> Felt {
    let h = helper_pkg::HelperData { value: x };
    return h.value;
}
";
        let lib_source = "\
// pad line 0
// pad line 1
// pad line 2
// pad line 3
// pad line 4
// pad line 5
// pad line 6
// pad line 7
// 😀😀 utf16 line 8
pub struct HelperData { pub value: Felt }
";
        let (dir, app_root, main_file, lib_file) = write_two_package_workspace(app_source, lib_source);
        let main_uri = Url::from_file_path(&main_file).unwrap();
        let lib_uri = Url::from_file_path(&lib_file).unwrap();

        let service = drained_backend();
        let server = service.inner();
        server.collect_diagnostics_sync(&app_root).expect("multi-package typecheck");
        assert!(server.is_ready());

        let call_pos = position_at(app_source, 3, 'H');
        let response = server
            .goto_definition(GotoDefinitionParams {
                text_document_position_params: position_params(&main_uri, call_pos),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
            })
            .await
            .expect("goto definition")
            .expect("target location");
        match response {
            tower_lsp::lsp_types::GotoDefinitionResponse::Scalar(location) => {
                assert_eq!(location.uri, lib_uri);
                assert_eq!(location.range.start.line, 9);
                assert_eq!(location.range.start.character, 0);
            }
            other => panic!("unexpected goto response: {other:?}"),
        }

        let references = server
            .references(ReferenceParams {
                text_document_position: position_params(&main_uri, call_pos),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
                context: ReferenceContext { include_declaration: true },
            })
            .await
            .expect("references")
            .expect("reference list");
        let lib_ref = references
            .iter()
            .find(|loc| loc.uri == lib_uri)
            .unwrap_or_else(|| panic!("expected reference in {lib_uri}, got {references:?}"));
        assert_eq!(lib_ref.range.start.line, 9);
        assert_eq!(lib_ref.range.start.character, 0);

        let main_type_ref = position_at(app_source, 3, 'H');
        assert!(
            references
                .iter()
                .any(|loc| loc.uri == main_uri && loc.range.start == main_type_ref),
            "expected main.psy type reference at {main_type_ref:?} in {references:?}"
        );
        assert!(
            references
                .iter()
                .all(|loc| loc.uri == lib_uri || loc.uri == main_uri),
            "unexpected URI in {references:?}"
        );

        let references_without_decl = server
            .references(ReferenceParams {
                text_document_position: position_params(&main_uri, call_pos),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
                context: ReferenceContext { include_declaration: false },
            })
            .await
            .expect("references without declaration")
            .expect("reference list without declaration");
        assert!(
            references_without_decl
                .iter()
                .all(|loc| !(loc.uri == lib_uri && loc.range.start == tower_lsp::lsp_types::Position::new(9, 0))),
            "declaration should be excluded: {references_without_decl:?}"
        );
        assert!(
            references_without_decl
                .iter()
                .any(|loc| loc.uri == main_uri && loc.range.start == main_type_ref),
            "expected main.psy reference when include_declaration is false: {references_without_decl:?}"
        );

        drop(dir);
    }

    #[tokio::test]
    #[serial]
    async fn references_respect_include_declaration_flag() {
        let (dir, root, file) = write_psy_workspace(VALID_MAIN);
        let uri = Url::from_file_path(&file).unwrap();
        let service = drained_backend();
        let server = service.inner();
        server.set_crate_path_graph_cache(root.clone(), entry_graph(&file));
        server.collect_diagnostics_sync(&root).expect("typecheck valid main");

        let decl = position_at(VALID_MAIN, 0, 'q');
        let usage = position_at(VALID_MAIN, 1, 'q');

        let from_usage_with_decl = server
            .references(ReferenceParams {
                text_document_position: position_params(&uri, usage),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
                context: ReferenceContext { include_declaration: true },
            })
            .await
            .expect("references from usage with decl")
            .expect("list");
        assert!(from_usage_with_decl.iter().any(|loc| loc.range.start == decl));
        assert!(from_usage_with_decl.iter().any(|loc| loc.range.start == usage));

        let from_usage_without_decl = server
            .references(ReferenceParams {
                text_document_position: position_params(&uri, usage),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
                context: ReferenceContext { include_declaration: false },
            })
            .await
            .expect("references from usage without decl")
            .expect("list");
        assert!(from_usage_without_decl.iter().all(|loc| loc.range.start != decl));
        assert!(from_usage_without_decl.iter().any(|loc| loc.range.start == usage));

        let from_decl_with_decl = server
            .references(ReferenceParams {
                text_document_position: position_params(&uri, decl),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
                context: ReferenceContext { include_declaration: true },
            })
            .await
            .expect("references from decl with decl")
            .expect("list");
        assert!(from_decl_with_decl.iter().any(|loc| loc.range.start == decl));
        assert!(from_decl_with_decl.iter().any(|loc| loc.range.start == usage));

        let from_decl_without_decl = server
            .references(ReferenceParams {
                text_document_position: position_params(&uri, decl),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                partial_result_params: PartialResultParams { partial_result_token: None },
                context: ReferenceContext { include_declaration: false },
            })
            .await
            .expect("references from decl without decl")
            .expect("list");
        assert!(from_decl_without_decl.iter().all(|loc| loc.range.start != decl));
        assert!(from_decl_without_decl.iter().any(|loc| loc.range.start == usage));

        drop(dir);
    }

    #[tokio::test]
    #[serial]
    async fn formatting_reports_exact_eof_range_for_all_document_shapes() {
        let cases = [
            ("fn main() {}", tower_lsp::lsp_types::Position::new(0, 12), "fn main()"),
            ("fn main() {}\n", tower_lsp::lsp_types::Position::new(1, 0), "fn main()"),
            ("fn main(q: Felt) -> Felt {\n    return q;\n}", tower_lsp::lsp_types::Position::new(2, 1), "return q;"),
            ("fn main(q: Felt) -> Felt {\n    return q;\n}\n", tower_lsp::lsp_types::Position::new(3, 0), "return q;"),
            ("// a😀b中\nfn main(q: Felt) -> Felt {\n    return q;\n}", tower_lsp::lsp_types::Position::new(3, 1), "return q;"),
        ];

        for (source, expected_end, expected_marker) in cases {
            let service = drained_backend();
            let server = service.inner();
            let (dir, root, file) = write_psy_workspace(source);
            let uri = Url::from_file_path(&file).unwrap();
            server.set_crate_path_graph_cache(root.clone(), entry_graph(&file));
            server.collect_diagnostics_sync(&root).expect("typecheck formatting fixture");

            let edits = server
                .formatting(DocumentFormattingParams {
                    text_document: text_document(&uri),
                    options: FormattingOptions::default(),
                    work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
                })
                .await
                .expect("formatting")
                .expect("edits");
            assert_eq!(edits.len(), 1);
            assert_eq!(edits[0].range.start, tower_lsp::lsp_types::Position::new(0, 0));
            assert_eq!(edits[0].range.end, expected_end, "source={source:?}");
            assert!(
                edits[0].new_text.contains(expected_marker),
                "source={source:?}, new_text={:?}",
                edits[0].new_text
            );
            drop(dir);
        }

        let service = drained_backend();
        let server = service.inner();
        let (dir, root, file) = write_psy_workspace(VALID_MAIN);
        let uri = Url::from_file_path(&file).unwrap();
        server.set_crate_path_graph_cache(root.clone(), entry_graph(&file));
        server.collect_diagnostics_sync(&root).expect("typecheck valid main");

        server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "psy".into(),
                    version: 1,
                    text: VALID_MAIN.into(),
                },
            })
            .await;
        let matching_edits = server
            .formatting(DocumentFormattingParams {
                text_document: text_document(&uri),
                options: FormattingOptions::default(),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await
            .expect("formatting matching open buffer")
            .expect("edits");
        assert_eq!(matching_edits[0].range.end, tower_lsp::lsp_types::Position::new(3, 0));
        assert!(matching_edits[0].new_text.contains("return q;"));

        server
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 2 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: Some(Range {
                        start: tower_lsp::lsp_types::Position::new(1, 11),
                        end: tower_lsp::lsp_types::Position::new(1, 12),
                    }),
                    range_length: None,
                    text: "q + 1".into(),
                }],
            })
            .await;
        let unsaved = server
            .formatting(DocumentFormattingParams {
                text_document: text_document(&uri),
                options: FormattingOptions::default(),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await
            .expect("formatting unsaved open buffer");
        assert!(unsaved.is_none());

        server
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 3 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: String::new(),
                }],
            })
            .await;
        let empty_unsaved = server
            .formatting(DocumentFormattingParams {
                text_document: text_document(&uri),
                options: FormattingOptions::default(),
                work_done_progress_params: WorkDoneProgressParams { work_done_token: None },
            })
            .await
            .expect("formatting empty unsaved open buffer");
        assert!(empty_unsaved.is_none());

        drop(dir);
    }

    #[tokio::test]
    async fn did_open_change_and_close_track_incremental_and_full_edits() {
        let service = drained_backend();
        let server = service.inner();
        let uri = Url::from_file_path("/tmp/psy-lsp-buffer/edit.psy").unwrap();
        let path = PathBuf::from("/tmp/psy-lsp-buffer/edit.psy");

        let https = Url::parse("https://example.com/edit.psy").unwrap();
        server
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: https, version: 1 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "ignored".into(),
                }],
            })
            .await;
        server
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 1 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "ignored".into(),
                }],
            })
            .await;
        assert!(server.get_document_text(&path).is_none());

        server
            .did_open(DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "psy".into(),
                    version: 1,
                    text: "let s = \"😀\";\nfn main() {}\n".into(),
                },
            })
            .await;

        server
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 2 },
                content_changes: vec![
                    TextDocumentContentChangeEvent {
                        range: Some(Range {
                            start: tower_lsp::lsp_types::Position::new(0, 9),
                            end: tower_lsp::lsp_types::Position::new(0, 11),
                        }),
                        range_length: None,
                        text: "中".into(),
                    },
                    TextDocumentContentChangeEvent {
                        range: Some(Range {
                            start: tower_lsp::lsp_types::Position::new(1, 3),
                            end: tower_lsp::lsp_types::Position::new(1, 7),
                        }),
                        range_length: None,
                        text: "run".into(),
                    },
                ],
            })
            .await;
        assert_eq!(server.get_document_text(&path).as_deref(), Some("let s = \"中\";\nfn run() {}\n"));

        server
            .did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 3 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "fn replaced() {}\n".into(),
                }],
            })
            .await;
        assert_eq!(server.get_document_text(&path).as_deref(), Some("fn replaced() {}\n"));

        let mut malformed = "abcdef".to_string();
        apply_content_changes(
            &mut malformed,
            vec![TextDocumentContentChangeEvent {
                range: Some(Range {
                    start: tower_lsp::lsp_types::Position::new(0, 4),
                    end: tower_lsp::lsp_types::Position::new(0, 2),
                }),
                range_length: None,
                text: "!".into(),
            }],
        );
        assert_eq!(malformed, "abcd!ef");

        server.did_close(DidCloseTextDocumentParams { text_document: text_document(&uri) }).await;
        assert!(server.get_document_text(&path).is_none());
    }

    #[tokio::test]
    #[serial]
    async fn did_save_invalidates_cache_for_dargo_toml_and_new_modules() {
        let service = drained_backend();
        let server = service.inner();
        let (dir, root, main_file) = write_dargo_workspace("fn main() {}\n", None);
        let main_uri = Url::from_file_path(&main_file).unwrap();
        let toml_uri = Url::from_file_path(root.join("Dargo.toml")).unwrap();
        let helper_file = root.join("src/helper.psy");
        let helper_uri = Url::from_file_path(&helper_file).unwrap();

        server
            .did_save(DidSaveTextDocumentParams {
                text_document: text_document(&main_uri),
                text: Some("fn main() {}\n".into()),
            })
            .await;
        assert_eq!(server.get_document_text(&main_file).as_deref(), Some("fn main() {}\n"));
        assert!(!server.is_ready());

        server
            .initialize(InitializeParams {
                root_uri: Some(Url::from_file_path(&root).unwrap()),
                ..Default::default()
            })
            .await
            .expect("initialize workspace");
        assert!(server.is_ready());
        assert!(server.get_cached_crate_path_graph(&root).is_some());

        let outside_dir = tempfile::tempdir().unwrap();
        let outside_psy = outside_dir.path().join("outside.psy");
        std::fs::write(&outside_psy, "fn x() {}").unwrap();
        let outside_toml = outside_dir.path().join("Dargo.toml");
        std::fs::write(&outside_toml, "").unwrap();
        server
            .did_save(DidSaveTextDocumentParams {
                text_document: text_document(&Url::from_file_path(&outside_psy).unwrap()),
                text: None,
            })
            .await;
        server
            .did_save(DidSaveTextDocumentParams {
                text_document: text_document(&Url::from_file_path(&outside_toml).unwrap()),
                text: None,
            })
            .await;
        assert!(server.get_cached_crate_path_graph(&root).is_some());

        std::fs::write(&main_file, "mod helper;\nfn main() -> Felt { return helper::val(); }\n").unwrap();
        server
            .did_save(DidSaveTextDocumentParams {
                text_document: text_document(&main_uri),
                text: None,
            })
            .await;
        assert!(server.get_last_diagnostics().is_some());

        std::fs::write(&helper_file, "pub fn val() -> Felt { return 7; }\n").unwrap();
        server
            .did_save(DidSaveTextDocumentParams {
                text_document: text_document(&helper_uri),
                text: None,
            })
            .await;
        assert!(server.get_last_diagnostics().is_none(), "new module save must clear error");

        std::fs::write(root.join("Dargo.toml"), "[package\nbroken").unwrap();
        server
            .did_save(DidSaveTextDocumentParams {
                text_document: text_document(&toml_uri),
                text: None,
            })
            .await;
        assert!(server.get_cached_crate_path_graph(&root).is_none());

        drop(dir);
    }

    #[tokio::test]
    #[serial]
    async fn multi_file_diagnostics_clear_previous_file_when_error_moves() {
        let (service, socket) = LspService::new(QLspSimple::new);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (mut client_read, mut client_write) = tokio::io::split(client_io);
        let server_task = tokio::spawn(Server::new(server_read, server_write, socket).serve(service));

        let (dir, root, main_file) = write_dargo_workspace(
            "mod helper;\nfn main( {\n",
            Some("pub fn val() -> Felt { return 1; }\n"),
        );
        let helper_file = root.join("src/helper.psy").canonicalize().unwrap();
        let root_uri = Url::from_file_path(&root).unwrap();
        let main_uri = Url::from_file_path(&main_file).unwrap();
        let helper_uri = Url::from_file_path(&helper_file).unwrap();

        write_lsp_message(
            &mut client_write,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "rootUri": root_uri.as_str(), "capabilities": {} }
            }),
        )
        .await;
        let init_response = tokio::time::timeout(std::time::Duration::from_secs(5), read_lsp_message(&mut client_read))
            .await
            .expect("timed out waiting for initialize response");
        assert_eq!(init_response.get("id").and_then(|v| v.as_i64()), Some(1));

        write_lsp_message(
            &mut client_write,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "method": "initialized",
                "params": {}
            }),
        )
        .await;
        let first_events = read_diagnostics_until_count(&mut client_read, 1).await;
        assert_eq!(first_events[0].0, main_uri);
        assert_eq!(first_events[0].1.len(), 1);

        std::fs::write(&main_file, "mod helper;\nfn main() -> Felt { return helper::val(); }\n").unwrap();
        std::fs::write(&helper_file, "pub fn val( {\n").unwrap();
        write_lsp_message(
            &mut client_write,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didSave",
                "params": { "textDocument": { "uri": main_uri.as_str() } }
            }),
        )
        .await;
        let move_events = read_diagnostics_until_count(&mut client_read, 2).await;
        assert_eq!(move_events[0], (main_uri.clone(), vec![]));
        assert_eq!(move_events[1].0, helper_uri);
        assert_eq!(move_events[1].1.len(), 1);

        std::fs::write(&helper_file, "pub fn val() -> Felt { return 1; }\n").unwrap();
        write_lsp_message(
            &mut client_write,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didSave",
                "params": { "textDocument": { "uri": helper_uri.as_str() } }
            }),
        )
        .await;
        let clear_events = read_diagnostics_until_count(&mut client_read, 1).await;
        assert_eq!(clear_events[0], (helper_uri, vec![]));

        drop(client_write);
        drop(client_read);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server_task).await;
        drop(dir);
    }

    #[test]
    #[serial]
    fn error_handling_covers_cycle_storage_preprocess_malformed_and_deep_nesting() {
        let (service, _) = quiet_backend();
        let server = service.inner();
        let (dir, root, file) = write_psy_workspace("fn main() {}");
        let root_uri = Url::from_file_path(&root).unwrap();
        let file_uri = Url::from_file_path(&file).unwrap();
        server.set_root_path(&root).unwrap();

        let cycle_bundle = server.diagnostic_bundle_for_error(TypeCheckError::Cycle("cycle detected".into()));
        assert_eq!(cycle_bundle.uri, Some(root_uri.clone()));
        assert_eq!(cycle_bundle.diagnostics.len(), 1);
        assert_eq!(cycle_bundle.diagnostics[0].range, dummy_range());
        assert_eq!(cycle_bundle.diagnostics[0].message, "cycle detected");

        let no_file_bundle = server.diagnostic_bundle_for_error(TypeCheckError::Parse(TypeCheckerErrorDescriptor {
            file: None,
            text_range: None,
            message: "orphan parse error".into(),
        }));
        assert_eq!(no_file_bundle.uri, Some(root_uri.clone()));
        assert_eq!(no_file_bundle.diagnostics[0].range, dummy_range());

        let node_a = root.join("a.psy");
        let node_b = root.join("b.psy");
        std::fs::write(&node_a, "pub fn a() {}\n").unwrap();
        std::fs::write(&node_b, "pub fn b() {}\n").unwrap();
        let mut cyclic = Graph::new();
        cyclic.add_edge(file.clone(), node_a.clone());
        cyclic.add_edge(node_a.clone(), node_b.clone());
        cyclic.add_edge(node_b, node_a);
        server.set_crate_path_graph_cache(root.clone(), cyclic);
        let cyclic_bundle = server.collect_diagnostics_sync(&root).expect("cyclic graph returns bundle");
        assert_eq!(cyclic_bundle.uri, Some(root_uri.clone()));
        assert_eq!(cyclic_bundle.diagnostics.len(), 1);
        assert!(
            cyclic_bundle.diagnostics[0].message.to_lowercase().contains("cycle"),
            "unexpected cycle message: {}",
            cyclic_bundle.diagnostics[0].message
        );

        server.set_crate_path_graph_cache(root.clone(), entry_graph(&file));
        std::fs::write(
            &file,
            "#[derive(Storage)]\nstruct Bad {\n    x: Map<Felt, Felt, 1>,\n}\nfn main() {}\n",
        )
        .unwrap();
        let storage_bundle = server.collect_diagnostics_sync(&root).expect("storage preprocess bundle");
        assert_eq!(storage_bundle.uri, Some(root_uri));
        assert_eq!(storage_bundle.diagnostics.len(), 1);
        assert_eq!(storage_bundle.diagnostics[0].range, dummy_range());
        assert!(
            storage_bundle.diagnostics[0].message.contains("Storage analysis error"),
            "unexpected storage error: {}",
            storage_bundle.diagnostics[0].message
        );

        for bad_source in [
            "fn main() { let x = 1;",
            "fn main() { let s = \"unterminated;\n}\n",
            "fn main() { let x = ((((((((((((((((((((((((((((((((((((((((((((((((1)))))))))))))))))))))))))))))))))))))))))))))))))); }\n",
        ] {
            std::fs::write(&file, bad_source).unwrap();
            let bundle = server.collect_diagnostics_sync(&root).expect("malformed source handled");
            if !bundle.diagnostics.is_empty() {
                assert_eq!(bundle.uri, Some(file_uri.clone()));
            }
        }

        drop(dir);
    }
}

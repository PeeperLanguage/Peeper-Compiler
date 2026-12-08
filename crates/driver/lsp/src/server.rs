//! The server: the files open in the editor, and what it does on each
//! notification and request.

mod requests;
mod sync;

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Instant;

use lsp_server::Message;
use lsp_server::Request;
use lsp_server::Response;
use lsp_types::CodeActionKind;
use lsp_types::CodeActionOptions;
use lsp_types::CodeActionProviderCapability;
use lsp_types::CompletionOptions;
use lsp_types::HoverProviderCapability;
use lsp_types::InitializeResult;
use lsp_types::OneOf;
use lsp_types::SemanticTokensFullOptions;
use lsp_types::SemanticTokensLegend;
use lsp_types::SemanticTokensOptions;
use lsp_types::SemanticTokensServerCapabilities;
use lsp_types::ServerCapabilities;
use lsp_types::TextDocumentSyncCapability;
use lsp_types::TextDocumentSyncKind;
use lsp_types::Url;
use machine::Machine;

use crate::HeldText;
use crate::checked::Checked;
use crate::convert;

/// What the server keeps between messages. It does no IO: what it sends
/// for a message is given back to the transport (`receive`).
pub struct Server {
    /// The machine the server checks and runs for.
    target: &'static Machine,
    /// The bundled libraries' names and src folders (`project::bundled_libraries`).
    packages: HashMap<String, PathBuf>,
    texts: HashMap<PathBuf, HeldText>,
    /// The messages to send for the message being handled.
    outgoing: Vec<Message>,
    /// Whether the editor takes versioned edits (`workspace_edit`); this
    /// and the next two are what it said at `initialize`.
    versioned_edits: bool,
    snippet_support: bool,
    /// Whether the editor asks for semantic tokens again when told to,
    /// which the server tells it after each compile (`check_pending`).
    refreshes_tokens: bool,
    /// How many requests the server sent, each with its own id.
    sent_requests: i32,
    pub(crate) checked: HashMap<PathBuf, Checked>, // by its project's folder, or a lone file (`project_of`)
    /// Files changed and not checked yet; their programs are checked once
    /// `deadline` passes.
    pub(crate) pending: HashSet<PathBuf>,
    pub deadline: Option<Instant>,
}

impl Server {
    /// A server that checks and runs for `target`, beside the bundled
    /// libraries `packages`, whose files are on the disk or, on a page,
    /// in `library_texts`, each file's path to its text.
    pub fn new(
        target: &'static Machine,
        packages: HashMap<String, PathBuf>,
        library_texts: HashMap<PathBuf, String>,
    ) -> Server {
        let texts = (library_texts.into_iter())
            .map(|(path, text)| {
                (
                    path,
                    HeldText {
                        text,
                        version: None,
                    },
                )
            })
            .collect();
        Server {
            target,
            packages,
            texts,
            outgoing: Vec::new(),
            versioned_edits: false,
            snippet_support: false,
            refreshes_tokens: false,
            sent_requests: 0,
            checked: HashMap::new(),
            pending: HashSet::new(),
            deadline: None,
        }
    }

    /// Handles `message` from the editor and gives back the messages to send
    /// for it: the answer to a request, and what a check publishes.
    pub fn receive(&mut self, message: Message) -> Vec<Message> {
        match message {
            Message::Request(request) if request.method == "initialize" => {
                let response = self.initialize(request);
                self.outgoing.push(Message::Response(response));
            }
            Message::Request(request) => {
                let response = self.answer_request(request);
                self.outgoing.push(Message::Response(response));
            }
            Message::Notification(notification) => {
                // A bad message is the client's mistake; serving goes on.
                if let Err(error) = self.apply_notification(notification) {
                    eprintln!("peeper lsp: {error}");
                }
            }
            Message::Response(_) => {} // to a refresh, which answers nothing
        }
        std::mem::take(&mut self.outgoing)
    }

    /// Keeps what the editor says it can do, and answers with what the
    /// server can do.
    fn initialize(&mut self, request: Request) -> Response {
        let editor = request.params;
        let says = |pointer: &str| editor.pointer(pointer) == Some(&serde_json::Value::Bool(true));
        self.versioned_edits = says("/capabilities/workspace/workspaceEdit/documentChanges");
        self.snippet_support =
            says("/capabilities/textDocument/completion/completionItem/snippetSupport");
        self.refreshes_tokens = says("/capabilities/workspace/semanticTokens/refreshSupport");
        let capabilities = ServerCapabilities {
            text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
            definition_provider: Some(OneOf::Left(true)),
            references_provider: Some(OneOf::Left(true)),
            document_highlight_provider: Some(OneOf::Left(true)),
            rename_provider: Some(OneOf::Left(true)),
            semantic_tokens_provider: Some(
                SemanticTokensServerCapabilities::SemanticTokensOptions(SemanticTokensOptions {
                    legend: SemanticTokensLegend {
                        token_types: convert::TOKEN_TYPES.to_vec(),
                        token_modifiers: vec![convert::READONLY],
                    },
                    full: Some(SemanticTokensFullOptions::Bool(true)),
                    ..SemanticTokensOptions::default()
                }),
            ),
            hover_provider: Some(HoverProviderCapability::Simple(true)),
            completion_provider: Some(CompletionOptions {
                trigger_characters: Some(vec![".".to_string(), ":".to_string()]),
                ..CompletionOptions::default()
            }),
            code_action_provider: Some(CodeActionProviderCapability::Options(CodeActionOptions {
                code_action_kinds: Some(vec![
                    CodeActionKind::QUICKFIX,
                    CodeActionKind::SOURCE_FIX_ALL,
                ]),
                ..CodeActionOptions::default()
            })),
            ..ServerCapabilities::default()
        };
        let result = InitializeResult {
            capabilities,
            server_info: None,
        };
        Response::new_ok(request.id, result)
    }
}

/// The file `uri` names, spelled as `project::canonical_path` spells it, so
/// it matches the paths of the program's files.
pub(crate) fn file_path(uri: &Url) -> Option<PathBuf> {
    project::canonical_path(&uri.to_file_path().ok()?).ok()
}

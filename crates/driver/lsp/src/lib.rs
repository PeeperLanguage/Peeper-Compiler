//! The language server: LSP over a connection (`peeper lsp` uses stdin and
//! stdout). It keeps the text of the files open in the editor and checks the
//! program a file belongs to when the file is opened, saved or closed, and
//! once typing pauses (`DEBOUNCE`) after changes; then it publishes the
//! diagnostics of the program's files, each with its help lines' fixes as
//! quick fixes. Go to definition and hover over a name read what the last
//! check recorded. Only the protocol is here: `project`
//! finds and loads the program and `compile` checks it.

mod checked;
mod convert;
mod server;

use std::error::Error;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use lsp_server::Connection;
use lsp_server::Message;
use lsp_types::CodeActionKind;
use lsp_types::CodeActionOptions;
use lsp_types::CodeActionProviderCapability;
use lsp_types::CompletionOptions;
use lsp_types::HoverProviderCapability;
use lsp_types::OneOf;
use lsp_types::SemanticTokensFullOptions;
use lsp_types::SemanticTokensLegend;
use lsp_types::SemanticTokensOptions;
use lsp_types::SemanticTokensServerCapabilities;
use lsp_types::ServerCapabilities;
use lsp_types::TextDocumentSyncCapability;
use lsp_types::TextDocumentSyncKind;
use machine::Machine;

use crate::server::Server;

type BoxError = Box<dyn Error + Send + Sync>;

/// How long typing must pause before changed files are checked: a check per
/// keystroke costs more than it shows (gopls waits the same way, its
/// `diagnosticsDelay`).
const DEBOUNCE: Duration = Duration::from_millis(200);

/// Serves the editor on stdin and stdout until it shuts the server down.
/// `libraries` holds the bundled libraries, as for `project::find`.
pub fn serve(libraries: &Path) -> Result<(), BoxError> {
    Machine::host()?; // the checks are for it
    let (connection, io_threads) = Connection::stdio();
    serve_connection(connection, libraries)?;
    io_threads.join()?;
    Ok(())
}

/// The host, the machine the editor checks for; `serve` does not start on
/// a machine with no target.
fn host() -> &'static Machine {
    Machine::host().expect("`serve` found the host")
}

/// Serves `connection` until the client shuts the server down. It takes the
/// connection so it drops on return, which lets the IO threads end before
/// `serve` joins them.
fn serve_connection(connection: Connection, libraries: &Path) -> Result<(), BoxError> {
    let capabilities = ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        definition_provider: Some(OneOf::Left(true)),
        references_provider: Some(OneOf::Left(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        rename_provider: Some(OneOf::Left(true)),
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                legend: SemanticTokensLegend {
                    token_types: convert::TOKEN_TYPES.to_vec(),
                    token_modifiers: vec![convert::READONLY],
                },
                full: Some(SemanticTokensFullOptions::Bool(true)),
                ..SemanticTokensOptions::default()
            },
        )),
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
    let editor = connection.initialize(serde_json::to_value(capabilities)?)?;
    let document_changes = editor.pointer("/capabilities/workspace/workspaceEdit/documentChanges");
    let versioned_edits = document_changes == Some(&serde_json::Value::Bool(true));
    let snippets =
        editor.pointer("/capabilities/textDocument/completion/completionItem/snippetSupport");
    let snippet_support = snippets == Some(&serde_json::Value::Bool(true));
    let refresh = editor.pointer("/capabilities/workspace/semanticTokens/refreshSupport");
    let refreshes_tokens = refresh == Some(&serde_json::Value::Bool(true));
    let mut server = Server::new(
        &connection,
        libraries,
        versioned_edits,
        snippet_support,
        refreshes_tokens,
    );
    loop {
        let message = match server.deadline {
            None => match connection.receiver.recv() {
                Ok(message) => message,
                Err(_) => return Ok(()), // the client is gone
            },
            Some(deadline) => {
                let wait = deadline.saturating_duration_since(Instant::now());
                match connection.receiver.recv_timeout(wait) {
                    Ok(message) => message,
                    Err(error) if error.is_timeout() => {
                        server.check_pending()?;
                        continue;
                    }
                    Err(_) => return Ok(()),
                }
            }
        };
        match message {
            Message::Request(request) => {
                if connection.handle_shutdown(&request)? {
                    return Ok(());
                }
                let response = server.answer_request(request);
                connection.sender.send(Message::Response(response))?;
            }
            Message::Notification(notification) => {
                // A bad message is the client's mistake; serving goes on.
                if let Err(error) = server.apply_notification(notification) {
                    eprintln!("peeper lsp: {error}");
                }
            }
            Message::Response(_) => {} // to a refresh, which answers nothing
        }
    }
}

/// A file open in the editor: its text, and the version the editor gave that
/// text, which a quick fix names so the editor refuses it once the text moves
/// on.
struct OpenFile {
    text: String,
    version: i32,
}

/// `project::load` reads an open file's text.
impl AsRef<str> for OpenFile {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

#[cfg(test)]
mod tests;

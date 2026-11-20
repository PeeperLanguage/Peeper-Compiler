//! Answering the editor's requests: hover, go to definition and code
//! actions.

use std::path::Path;
use std::path::PathBuf;

use lsp_server::ErrorCode;
use lsp_server::Request;
use lsp_server::RequestId;
use lsp_server::Response;
use lsp_types::CodeAction;
use lsp_types::CodeActionKind;
use lsp_types::CodeActionOrCommand;
use lsp_types::CodeActionParams;
use lsp_types::Hover;
use lsp_types::HoverContents;
use lsp_types::Location;
use lsp_types::MarkupContent;
use lsp_types::MarkupKind;
use lsp_types::TextDocumentPositionParams;
use lsp_types::Url;

use crate::checked::Checked;
use crate::convert::range;
use crate::host;
use crate::server::Server;
use crate::server::file_path;

impl Server<'_> {
    /// Answers go to definition with where the name at the given place is
    /// declared, and hover with what it is, or what the keyword there does
    /// (`editor::hover`); both answer null when neither is there. Other
    /// requests are unknown.
    pub(crate) fn answer_request(&self, request: Request) -> Response {
        let Request { id, method, params } = request;
        let place: TextDocumentPositionParams = match method.as_str() {
            "textDocument/codeAction" => return self.answer_code_actions(id, params),
            // Both requests' parameters hold the place, and more to ignore.
            "textDocument/definition" | "textDocument/hover" => {
                match serde_json::from_value(params) {
                    Ok(place) => place,
                    Err(error) => return invalid_params(id, &error),
                }
            }
            _ => {
                let code = ErrorCode::MethodNotFound as i32;
                return Response::new_err(id, code, format!("unknown request `{method}`"));
            }
        };
        let Some(file) = file_path(&place.text_document.uri) else {
            return Response::new_ok(id, None::<()>);
        };
        let modules: Vec<_> = (self.modules_of(&file))
            .map(|(checked, module)| (&checked.found, module))
            .collect();
        // LSP counts lines and columns from 0.
        let (line, column) = (
            place.position.line as usize + 1,
            place.position.character as usize + 1,
        );
        if method == "textDocument/definition" {
            let location =
                editor::definition(&modules, line, column).and_then(|(file, declared)| {
                    let uri = Url::from_file_path(&file.path).ok()?;
                    let range = range(file, declared);
                    serde_json::to_value(Location { uri, range }).ok()
                });
            return Response::new_ok(id, location);
        }
        let hover = editor::hover(&modules, line, column, host().pointer_bits);
        Response::new_ok(id, hover.and_then(markdown_hover))
    }

    /// The module read from `file` in each program last checked that holds
    /// it, in the order of what it is kept by, with what that check keeps. A module
    /// read from other text than the editor now has, before a check or after
    /// one that could not load, is left out: its places are not the
    /// editor's.
    pub(crate) fn modules_of<'a>(
        &'a self,
        file: &Path,
    ) -> impl Iterator<Item = (&'a Checked, &'a model::program::Module)> {
        let open = self.open_files.get(file);
        let mut programs: Vec<(&PathBuf, &Checked)> = self.checked.iter().collect();
        programs.sort_unstable_by_key(|&(entry, _)| entry);
        programs.into_iter().filter_map(move |(_, checked)| {
            let module = checked.found.program.as_ref()?.module_of(file)?;
            let current = open.is_none_or(|open| open.text == module.ast.file.text);
            current.then_some((checked, module))
        })
    }

    /// Answers a code action request with the kinds it asks for: the quick
    /// fixes of the diagnostics it names, which the published diagnostics
    /// carry in their `data`, and the file's sure fixes as one `source.fixAll`
    /// action. A fix-on-save request asks for `source.fixAll` only, so it gets
    /// no guesses. An editor that takes no versioned edits cannot refuse a
    /// fix made for older text, so it gets none until its text is checked.
    pub(crate) fn answer_code_actions(&self, id: RequestId, params: serde_json::Value) -> Response {
        let params: CodeActionParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => return invalid_params(id, &error),
        };
        let mut actions = Vec::new();
        let file = file_path(&params.text_document.uri);
        let checked = file
            .as_ref()
            .is_some_and(|file| self.modules_of(file).next().is_some());
        if !self.versioned_edits && !checked {
            return Response::new_ok(id, actions);
        }
        let only = params.context.only.as_ref();
        let named = params.context.diagnostics.into_iter();
        for diagnostic in named.filter(|_| asks_for(only, &CodeActionKind::QUICKFIX)) {
            let fixes = diagnostic
                .data
                .clone()
                .map(serde_json::from_value::<Vec<CodeAction>>);
            for action in fixes.and_then(Result::ok).unwrap_or_default() {
                actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                    diagnostics: Some(vec![diagnostic.clone()]),
                    ..action
                }));
            }
        }
        let fix_all = file
            .filter(|_| asks_for(only, &CodeActionKind::SOURCE_FIX_ALL))
            .and_then(|file| {
                (self.modules_of(&file))
                    .find_map(|(checked, _)| checked.fix_all.get(&file))
                    .cloned()
            });
        actions.extend(fix_all.map(CodeActionOrCommand::CodeAction));
        Response::new_ok(id, actions)
    }
}

/// A hover answer holding `value`, Markdown.
pub(crate) fn markdown_hover(value: String) -> Option<serde_json::Value> {
    let hover = Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        }),
        range: None,
    };
    serde_json::to_value(hover).ok()
}

/// The answer to the request `id` whose parameters are not what it takes.
pub(crate) fn invalid_params(id: RequestId, error: &serde_json::Error) -> Response {
    Response::new_err(id, ErrorCode::InvalidParams as i32, error.to_string())
}

/// Whether a code action request that asks only for the kinds `only` (all
/// kinds when `None`) asks for `kind`: a kind covers the kinds below it, as
/// `source` covers `source.fixAll`.
pub(crate) fn asks_for(only: Option<&Vec<CodeActionKind>>, kind: &CodeActionKind) -> bool {
    let wanted = kind.as_str();
    only.is_none_or(|only| {
        only.iter().any(|asked| {
            let asked = asked.as_str();
            wanted == asked
                || wanted
                    .strip_prefix(asked)
                    .is_some_and(|rest| rest.starts_with('.'))
        })
    })
}

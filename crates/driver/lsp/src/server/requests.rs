//! Answering the editor's requests: hover, go to definition, completion
//! and code actions.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use diagnostics::fix::Fix;
use diagnostics::printer;
use eval::interpreter::program::Stream;
use lsp_server::ErrorCode;
use lsp_server::Request;
use lsp_server::RequestId;
use lsp_server::Response;
use lsp_types::CodeAction;
use lsp_types::CodeActionKind;
use lsp_types::CodeActionOrCommand;
use lsp_types::CodeActionParams;
use lsp_types::CompletionItem;
use lsp_types::CompletionItemKind;
use lsp_types::CompletionTextEdit;
use lsp_types::DocumentHighlight;
use lsp_types::Hover;
use lsp_types::HoverContents;
use lsp_types::InsertTextFormat;
use lsp_types::Location;
use lsp_types::MarkupContent;
use lsp_types::MarkupKind;
use lsp_types::Position;
use lsp_types::ReferenceParams;
use lsp_types::RenameParams;
use lsp_types::SemanticTokensParams;
use lsp_types::TextDocumentPositionParams;
use lsp_types::TextEdit;
use lsp_types::Url;
use project::manifest;
use serde_json::json;
use source::Origin;
use source::Owner;
use source::SourceFile;
use source::SourceMap;

use crate::checked::Checked;
use crate::convert::range;
use crate::convert::semantic_tokens;
use crate::convert::workspace_edit;
use crate::server::Server;
use crate::server::file_path;

impl Server {
    /// Answers go to definition with where the name at the given place is
    /// declared, hover with what it is, or what the keyword there does
    /// (`editor::hover`), and completion with the names that may be written
    /// there (`editor::completion`); each answers null when none is there.
    /// References and document highlight answer every place the name there
    /// is written, from the kept facts of the last compile
    /// (`editor::references`), in every file or in the one asked about.
    /// Rename edits each of those places, or fails saying why it is refused
    /// (`editor::rename`). Semantic tokens color each name by what it stands
    /// for (`editor::name_classes`). `peeper/run` runs the project its
    /// params hold (`answer_run`). Shutdown answers at once. Other requests
    /// are unknown.
    pub(crate) fn answer_request(&self, request: Request) -> Response {
        let Request { id, method, params } = request;
        let (place, include_declaration): (TextDocumentPositionParams, bool) = match method.as_str()
        {
            "textDocument/codeAction" => return self.answer_code_actions(id, params),
            "textDocument/references" => match serde_json::from_value::<ReferenceParams>(params) {
                Ok(params) => (
                    params.text_document_position,
                    params.context.include_declaration,
                ),
                Err(error) => return invalid_params(id, &error),
            },
            // These requests' parameters hold the place, and more to ignore.
            "textDocument/definition"
            | "textDocument/hover"
            | "textDocument/completion"
            | "textDocument/documentHighlight" => match serde_json::from_value(params) {
                Ok(place) => (place, true),
                Err(error) => return invalid_params(id, &error),
            },
            "textDocument/rename" => return self.answer_rename(id, params),
            "textDocument/semanticTokens/full" => return self.answer_semantic_tokens(id, params),
            "peeper/run" => return self.answer_run(id, params),
            "shutdown" => return Response::new_ok(id, ()), // nothing to save
            _ => {
                let code = ErrorCode::MethodNotFound as i32;
                return Response::new_err(id, code, format!("unknown request `{method}`"));
            }
        };
        let Some(file) = file_path(&place.text_document.uri) else {
            return Response::new_ok(id, None::<()>);
        };
        // LSP counts lines and columns from 0.
        let (line, column) = (
            place.position.line as usize + 1,
            place.position.character as usize + 1,
        );
        if method == "textDocument/references" || method == "textDocument/documentHighlight" {
            let mut places = Vec::new();
            for (checked, _) in self.modules_of(&file) {
                let Some(program) = self.checked_program(checked) else {
                    continue;
                };
                let mut found = editor::references(program, &checked.results, &file, line, column);
                if !include_declaration
                    && !found.is_empty()
                    && let Some((declared, at)) =
                        editor::definition(&[program], &file, line, column, self.target)
                {
                    found.retain(|(written, span)| written.path != declared.path || *span != at);
                }
                places.extend(found);
            }
            places.dedup_by(|a, b| a.0.path == b.0.path && a.1 == b.1);
            if method == "textDocument/references" {
                let locations: Vec<Location> = (places.into_iter())
                    .filter_map(|(written, span)| {
                        let uri = Url::from_file_path(&written.path).ok()?;
                        Some(Location {
                            uri,
                            range: range(written, span),
                        })
                    })
                    .collect();
                return Response::new_ok(id, locations);
            }
            let highlights: Vec<DocumentHighlight> = (places.into_iter())
                .filter(|(written, _)| Path::new(&written.path) == file)
                .map(|(written, span)| DocumentHighlight {
                    range: range(written, span),
                    kind: None,
                })
                .collect();
            return Response::new_ok(id, highlights);
        }
        // A change no check has seen yet: each program holding the file is
        // loaded again with the open files, keeping what it can of the
        // previous load. Otherwise use the latest loaded programs.
        let loaded: Vec<model::program::Program>;
        let programs: Vec<&model::program::Program> = if self.pending.is_empty() {
            (self.modules_of(&file))
                .filter_map(|(checked, _)| checked.program.as_ref())
                .collect()
        } else {
            loaded = (self.projects_holding(&file).into_iter())
                .filter_map(|(key, project)| {
                    let project = project.ok()?; // no project to load
                    let load = self
                        .checked
                        .get(&key)
                        .and_then(|checked| checked.program.as_ref())
                        .map_or(project::Load::Fresh, project::Load::Reuse);
                    Some(project::load(&project, &self.texts, load))
                })
                .collect();
            loaded.iter().collect()
        };
        if method == "textDocument/definition" {
            let location = editor::definition(&programs, &file, line, column, self.target)
                .and_then(|(file, declared)| {
                    let uri = Url::from_file_path(&file.path).ok()?;
                    let range = range(file, declared);
                    serde_json::to_value(Location { uri, range }).ok()
                });
            return Response::new_ok(id, location);
        }
        if method == "textDocument/completion" {
            let items = editor::completion(
                &programs,
                &file,
                line,
                column,
                self.target,
                self.snippet_support,
            )
            .map(|result| completion_items(result, place.position));
            return Response::new_ok(id, items);
        }
        let hover = editor::hover(&programs, &file, line, column, self.target);
        let hover = hover.and_then(|value| {
            let contents = HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value,
            });
            let range = None;
            serde_json::to_value(Hover { contents, range }).ok()
        });
        Response::new_ok(id, hover)
    }

    /// Whether `written`, a file as a program read it, is the text the
    /// editor has for it, or the editor has it closed: else its places
    /// are not the editor's.
    fn is_editor_text(&self, written: &SourceFile) -> bool {
        let held = self.texts.get(Path::new(&written.path));
        held.is_none_or(|held| held.text == written.text)
    }

    /// The module read from `file` in each project's latest load, in project
    /// key order, with its check state. Before a pending edit is loaded, an
    /// old module with different text is left out (`is_editor_text`).
    pub(crate) fn modules_of<'a>(
        &'a self,
        file: &Path,
    ) -> impl Iterator<Item = (&'a Checked, &'a model::program::Module)> {
        let mut programs: Vec<(&PathBuf, &Checked)> = self.checked.iter().collect();
        programs.sort_unstable_by_key(|&(entry, _)| entry);
        programs.into_iter().filter_map(move |(_, checked)| {
            let module = checked.program.as_ref()?.module_of(file)?;
            self.is_editor_text(&module.ast.file)
                .then_some((checked, module))
        })
    }

    /// A graph with current kept facts. A failed load retains results only
    /// for reuse. A pending edit anywhere in this project can add uses that
    /// are absent from the current results.
    fn checked_program<'a>(&self, checked: &'a Checked) -> Option<&'a model::program::Program> {
        let program = checked.program.as_ref()?;
        let has_pending_edit = self
            .pending
            .iter()
            .any(|file| file.starts_with(&program.root) || program.module_of(file).is_some());
        (program.checkable && !has_pending_edit).then_some(program)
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

/// Keeps the editor's order in `sort_text` and replaces the whole word when
/// inserting a snippet or when default insertion would leave a suffix.
impl Server {
    /// Answers semantic tokens with what each name of the file stands for,
    /// from the last compile of a program holding it; null while the file
    /// has a change no compile has seen (`modules_of`), whose places the
    /// facts would miss.
    /// The editor keeps its colors until then, and asks again when told to
    /// after the compile (`check_pending`).
    fn answer_semantic_tokens(&self, id: RequestId, params: serde_json::Value) -> Response {
        let params: SemanticTokensParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => return invalid_params(id, &error),
        };
        let Some(file) = file_path(&params.text_document.uri) else {
            return Response::new_ok(id, None::<()>);
        };
        for (checked, module) in self.modules_of(&file) {
            let Some(program) = self.checked_program(checked) else {
                continue;
            };
            let classes = editor::name_classes(program, &checked.results, &file);
            return Response::new_ok(id, semantic_tokens(&module.ast.file, classes));
        }
        Response::new_ok(id, None::<()>)
    }

    /// Answers `peeper/run`: compiles the project its `files` make up, each
    /// file's path in the project to its text, peeper.toml and
    /// src/main.peep at the least, and runs it with no backend
    /// (`compile::interpret`). The files are read in place of a disk, with
    /// the held texts no editor opened, a page's bundled libraries, and
    /// nothing the editor has open is, so a run needs no other message.
    /// Gives its `diagnostics` as a terminal shows them, in its colors, and
    /// `run`, null unless they let it start, with its `output` in the order
    /// it wrote it (a panic's text last), each piece a `text` and its
    /// `stream`, and its `exit_code`.
    fn answer_run(&self, id: RequestId, mut params: serde_json::Value) -> Response {
        let files: HashMap<PathBuf, String> = match serde_json::from_value(params["files"].take()) {
            Ok(files) => files,
            Err(error) => return invalid_params(id, &error),
        };
        let not_run = |message: String| json!({ "diagnostics": message, "run": null });
        let printed = |found: &[diagnostics::Diagnostic], map: &SourceMap| {
            let mut printed = Vec::new();
            printer::print(&mut printed, found, map, Some(&lexer::highlights))
                .expect("writing to memory cannot fail");
            String::from_utf8_lossy(&printed).into_owned()
        };
        let manifest_file = Path::new(manifest::FILE_NAME);
        let read = match files.get(manifest_file) {
            Some(text) => manifest::parse(text, manifest_file),
            None => Err(format!("no {} in this project", manifest::FILE_NAME)),
        };
        // Paths stay as the files name them, so messages name them so too.
        let project = match project::project_in(PathBuf::new(), read, self.packages.clone()) {
            Ok(project) if project.entry.is_none() => {
                let message = manifest::library_has_no_main(&project.name);
                return Response::new_ok(id, not_run(message));
            }
            Ok(project) => project,
            Err(problem) => {
                let none = SourceMap::new(Vec::new()); // it is about no place in a file
                return Response::new_ok(id, not_run(printed(&[problem], &none)));
            }
        };
        let libraries = (self.texts.iter())
            .filter(|(_, held)| held.version.is_none())
            .map(|(path, held)| (path.clone(), held.text.as_str()));
        let given = (files.iter()).map(|(path, text)| (path.clone(), text.as_str()));
        let texts: HashMap<PathBuf, &str> = libraries.chain(given).collect();
        let program = project::load(&project, &texts, project::Load::Fresh);
        let (results, ran) = compile::interpret(&program, self.target);
        let ran = ran.map(|ran| {
            let output: Vec<serde_json::Value> = (ran.output.iter())
                .map(|written| {
                    let stream = match written.stream {
                        Stream::Stdout => "stdout",
                        Stream::Stderr => "stderr",
                    };
                    json!({ "stream": stream, "text": String::from_utf8_lossy(&written.text) })
                })
                .collect();
            json!({ "output": output, "exit_code": ran.exit_code })
        });
        let found = compile::reported(&program, &results);
        let diagnostics = printed(&found, &program.source_map());
        Response::new_ok(id, json!({ "diagnostics": diagnostics, "run": ran }))
    }

    /// Answers a rename with an edit of each place the name is written in
    /// the program of a project holding the file (`editor::rename`), from
    /// its last compile, or an error saying why it is refused.
    fn answer_rename(&self, id: RequestId, params: serde_json::Value) -> Response {
        let params: RenameParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => return invalid_params(id, &error),
        };
        let place = params.text_document_position;
        let Some(file) = file_path(&place.text_document.uri) else {
            return Response::new_ok(id, None::<()>);
        };
        // LSP counts lines and columns from 0.
        let at = (
            file.as_path(),
            place.position.line as usize + 1,
            place.position.character as usize + 1,
        );
        let refused = |message: String| {
            Response::new_err(id.clone(), ErrorCode::RequestFailed as i32, message)
        };
        for (key, project) in self.projects_holding(&file) {
            let Ok(project) = project else {
                continue; // its project file gives no project to rename in
            };
            let Some(checked) = self.checked.get(&key) else {
                continue;
            };
            let Some(program) = self.checked_program(checked) else {
                return refused(
                    "the project changed since the last check; rename once it is checked"
                        .to_string(),
                );
            };
            let places = match editor::rename(
                program,
                &checked.results,
                &project.name,
                at,
                &params.new_name,
            ) {
                Ok(places) => places,
                Err(message) => return refused(message),
            };
            let fixes: Vec<Fix> = (places.into_iter())
                .map(|(written, span)| Fix {
                    at: Origin {
                        owner: Owner::File(written.clone()),
                        span,
                    },
                    new_text: params.new_name.clone(),
                })
                .collect();
            let map = program.source_map();
            let edit = workspace_edit(&fixes, &map, &self.texts, self.versioned_edits);
            return Response::new_ok(id, edit);
        }
        refused("no program holds this file".to_string())
    }
}

fn completion_items(result: editor::Completions<'_>, cursor: Position) -> Vec<CompletionItem> {
    let range = range(result.file, result.word);
    result
        .items
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            let kind = match name.kind {
                editor::NameKind::Function => CompletionItemKind::FUNCTION,
                editor::NameKind::Method => CompletionItemKind::METHOD,
                editor::NameKind::Field => CompletionItemKind::FIELD,
                editor::NameKind::EnumCase => CompletionItemKind::ENUM_MEMBER,
                editor::NameKind::Variable => CompletionItemKind::VARIABLE,
                editor::NameKind::Constant => CompletionItemKind::CONSTANT,
                editor::NameKind::Type => CompletionItemKind::STRUCT,
                editor::NameKind::Interface => CompletionItemKind::INTERFACE,
                editor::NameKind::Enum => CompletionItemKind::ENUM,
                editor::NameKind::Module => CompletionItemKind::MODULE,
                editor::NameKind::TypeParameter => CompletionItemKind::TYPE_PARAMETER,
            };
            let label = name.name.to_string();
            let (insert_text_format, filter_text, edit) = if let Some(snippet) = name.snippet {
                let mut edit = TextEdit {
                    range,
                    new_text: snippet.text,
                };
                let filter = snippet.prefix.map(|(start, filter)| {
                    edit.range.start = crate::convert::position(result.file, start as usize);
                    filter
                });
                (Some(InsertTextFormat::SNIPPET), filter, Some(edit))
            } else {
                let edit = (cursor < range.end).then(|| TextEdit {
                    range,
                    new_text: label.clone(),
                });
                (None, None, edit)
            };
            CompletionItem {
                label,
                kind: Some(kind),
                detail: name.declared,
                sort_text: Some(format!("{index:05}")),
                insert_text_format,
                filter_text,
                text_edit: edit.map(CompletionTextEdit::Edit),
                ..CompletionItem::default()
            }
        })
        .collect()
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

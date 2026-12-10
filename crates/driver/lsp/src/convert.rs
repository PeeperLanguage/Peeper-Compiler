//! Turning the compiler's diagnostics, fixes and spans into LSP values.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use diagnostics::Severity;
use diagnostics::fix::Fix;
use editor::NameClass;
use lsp_types::CodeAction;
use lsp_types::CodeActionKind;
use lsp_types::DiagnosticRelatedInformation;
use lsp_types::DiagnosticSeverity;
use lsp_types::DocumentChanges;
use lsp_types::Location;
use lsp_types::NumberOrString;
use lsp_types::OneOf;
use lsp_types::OptionalVersionedTextDocumentIdentifier;
use lsp_types::Position;
use lsp_types::Range;
use lsp_types::SemanticToken;
use lsp_types::SemanticTokenModifier;
use lsp_types::SemanticTokenType;
use lsp_types::SemanticTokens;
use lsp_types::TextDocumentEdit;
use lsp_types::TextEdit;
use lsp_types::Url;
use lsp_types::WorkspaceEdit;
use source::SourceFile;
use source::SourceMap;
use source::Span;

use crate::HeldText;

/// Each help line of `diagnostic` that has fixes, as one quick fix whose
/// edits apply together (`workspace_edit`). A help line with a fix in a file
/// that has no URI is left out, so a fix is never applied in part.
pub(crate) fn quick_fixes(
    diagnostic: &diagnostics::Diagnostic,
    map: &SourceMap,
    texts: &HashMap<PathBuf, HeldText>,
    versioned: bool,
) -> Vec<CodeAction> {
    let fixable = diagnostic
        .notes
        .iter()
        .filter(|note| !note.fixes().is_empty());
    fixable
        .filter_map(|note| {
            Some(CodeAction {
                title: note.text.clone(),
                kind: Some(CodeActionKind::QUICKFIX),
                is_preferred: Some(note.has_sure_fix()),
                edit: Some(workspace_edit(note.fixes(), map, texts, versioned)?),
                ..CodeAction::default()
            })
        })
        .collect()
}
/// `fixes` as one edit of the files they touch. When the editor takes
/// `versioned` edits (`documentChanges`), each file's edits name the version
/// of the open text they were made for (`texts`), so the editor refuses
/// them once that text has changed; else they go in `changes`, unversioned.
/// `None` when a fix is in a file that has no URI, or there are no fixes.
pub(crate) fn workspace_edit<'f>(
    fixes: impl IntoIterator<Item = &'f Fix>,
    map: &SourceMap,
    texts: &HashMap<PathBuf, HeldText>,
    versioned: bool,
) -> Option<WorkspaceEdit> {
    let mut documents: Vec<TextDocumentEdit> = Vec::new();
    for fix in fixes {
        let (file, span) = map.locate(&fix.at);
        let uri = Url::from_file_path(&file.path).ok()?;
        let edit = OneOf::Left(TextEdit {
            range: range(file, span),
            new_text: fix.new_text.clone(),
        });
        if let Some(document) = documents
            .iter_mut()
            .find(|document| document.text_document.uri == uri)
        {
            document.edits.push(edit);
        } else {
            let held = texts.get(Path::new(&file.path));
            let text_document = OptionalVersionedTextDocumentIdentifier {
                uri,
                version: held.and_then(|held| held.version), // none: not open
            };
            documents.push(TextDocumentEdit {
                text_document,
                edits: vec![edit],
            });
        }
    }
    if documents.is_empty() {
        return None;
    }
    if versioned {
        return Some(WorkspaceEdit {
            document_changes: Some(DocumentChanges::Edits(documents)),
            ..WorkspaceEdit::default()
        });
    }
    let changes = documents.into_iter().map(|document| {
        let edits = document.edits.into_iter().map(|edit| match edit {
            OneOf::Left(edit) => edit,
            OneOf::Right(annotated) => annotated.text_edit,
        });
        (document.text_document.uri, edits.collect())
    });
    Some(WorkspaceEdit {
        changes: Some(changes.collect()),
        ..WorkspaceEdit::default()
    })
}
/// `diagnostic` in LSP form: the primary label gives the range and its text
/// the message's second line, the other labels are related information, the
/// notes follow the message, and the quick fixes go in `data` for a later
/// code action request. Then a hint for each span of hint labels with text in
/// the primary label's file.
pub(crate) fn lsp_diagnostics(
    diagnostic: &diagnostics::Diagnostic,
    map: &SourceMap,
    texts: &HashMap<PathBuf, HeldText>,
    versioned: bool,
) -> Vec<lsp_types::Diagnostic> {
    let message = diagnostic.full_message();
    let primary = diagnostic.labels.first().map_or(Range::default(), |label| {
        let (file, span) = map.locate(&label.at);
        range(file, span)
    });
    // Labels on one span are one entry with their texts in order, as the
    // terminal draws them, so the editor's hover and inline text agree.
    let mut related: Vec<DiagnosticRelatedInformation> = Vec::new();
    for label in diagnostic.labels.iter().skip(1) {
        let (file, span) = map.locate(&label.at);
        let Ok(uri) = Url::from_file_path(&file.path) else {
            continue;
        };
        let location = Location {
            uri,
            range: range(file, span),
        };
        let Some(entry) = related.iter_mut().find(|entry| entry.location == location) else {
            related.push(DiagnosticRelatedInformation {
                location,
                message: label.message.clone(),
            });
            continue;
        };
        if !entry.message.is_empty() && !label.message.is_empty() {
            entry.message.push_str(", ");
        }
        entry.message.push_str(&label.message);
    }
    let severity = |severity| match severity {
        Severity::Error => DiagnosticSeverity::ERROR,
        Severity::Warning => DiagnosticSeverity::WARNING,
        Severity::Info => DiagnosticSeverity::INFORMATION,
        Severity::Hint => DiagnosticSeverity::HINT,
    };
    let code = Some(NumberOrString::String(diagnostic.code.id.to_string()));
    let source = Some("peeper".to_string());
    // A hint points back to its diagnostic, as rust-analyzer's do, so an
    // editor shows it as part of it: Zed then draws the label as a hint
    // (grey), not as related information (blue).
    let primary_uri = (diagnostic.labels.first())
        .and_then(|label| Url::from_file_path(&map.locate(&label.at).0.path).ok());
    let hints = (related.iter())
        .filter(|entry| Some(&entry.location.uri) == primary_uri.as_ref())
        .filter(|entry| !entry.message.is_empty())
        .map(|entry| lsp_types::Diagnostic {
            range: entry.location.range,
            severity: Some(severity(Severity::Hint)),
            code: code.clone(),
            source: source.clone(),
            message: entry.message.clone(),
            related_information: Some(vec![DiagnosticRelatedInformation {
                location: Location {
                    uri: entry.location.uri.clone(),
                    range: primary,
                },
                message: diagnostic.message.clone(),
            }]),
            ..lsp_types::Diagnostic::default()
        })
        .collect::<Vec<_>>();
    let main = lsp_types::Diagnostic {
        range: primary,
        severity: Some(severity(diagnostic.code.severity)),
        code,
        source,
        message,
        related_information: Some(related),
        data: match quick_fixes(diagnostic, map, texts, versioned) {
            fixes if fixes.is_empty() => None,
            fixes => serde_json::to_value(fixes).ok(),
        },
        ..lsp_types::Diagnostic::default()
    };
    std::iter::once(main).chain(hints).collect()
}
pub(crate) fn range(file: &SourceFile, span: Span) -> Range {
    Range {
        start: position(file, span.start as usize),
        end: position(file, span.end as usize),
    }
}
/// The LSP position of `offset` in `file`: a 0-based line, and a column in
/// UTF-16 code units, as LSP counts them by default.
pub(crate) fn position(file: &SourceFile, offset: usize) -> Position {
    let (line, column) = file.utf16_position(offset);
    Position::new(line as u32 - 1, column as u32 - 1)
}

/// The token types the server names, in the order of the legend it gives
/// the editor; a token names one by its place here.
pub(crate) const TOKEN_TYPES: [SemanticTokenType; 12] = [
    SemanticTokenType::NAMESPACE,
    SemanticTokenType::TYPE,
    SemanticTokenType::STRUCT,
    SemanticTokenType::INTERFACE,
    SemanticTokenType::ENUM,
    SemanticTokenType::TYPE_PARAMETER,
    SemanticTokenType::FUNCTION,
    SemanticTokenType::METHOD,
    SemanticTokenType::PROPERTY,
    SemanticTokenType::PARAMETER,
    SemanticTokenType::VARIABLE,
    SemanticTokenType::ENUM_MEMBER,
];

/// The one token modifier, `readonly`, the first bit of a token's modifiers.
pub(crate) const READONLY: SemanticTokenModifier = SemanticTokenModifier::READONLY;

/// `classes`, the names of `file` (`editor::name_classes`), as semantic
/// tokens: each by its line and column from the one before, its length, its
/// type's place in `TOKEN_TYPES` and its modifiers. A name over more than
/// one line has no token, as LSP has none for it.
pub(crate) fn semantic_tokens(
    file: &SourceFile,
    classes: Vec<(Span, NameClass)>,
) -> SemanticTokens {
    let mut data = Vec::with_capacity(classes.len());
    let mut previous = Position::default();
    for (span, class) in classes {
        let Range { start, end } = range(file, span);
        if start.line != end.line {
            continue;
        }
        let (token_type, modifiers) = match class {
            NameClass::Module => (SemanticTokenType::NAMESPACE, 0),
            NameClass::Type => (SemanticTokenType::TYPE, 0),
            NameClass::Struct => (SemanticTokenType::STRUCT, 0),
            NameClass::Interface => (SemanticTokenType::INTERFACE, 0),
            NameClass::Enum => (SemanticTokenType::ENUM, 0),
            NameClass::TypeParameter => (SemanticTokenType::TYPE_PARAMETER, 0),
            NameClass::Function => (SemanticTokenType::FUNCTION, 0),
            NameClass::Method => (SemanticTokenType::METHOD, 0),
            NameClass::Field => (SemanticTokenType::PROPERTY, 0),
            NameClass::EnumCase => (SemanticTokenType::ENUM_MEMBER, 0),
            NameClass::Parameter => (SemanticTokenType::PARAMETER, 0),
            NameClass::Variable => (SemanticTokenType::VARIABLE, 0),
            NameClass::Constant => (SemanticTokenType::VARIABLE, 1), // readonly
        };
        let token_type = (TOKEN_TYPES.iter())
            .position(|named| *named == token_type)
            .expect("each class's token type is in the legend") as u32;
        let delta_line = start.line - previous.line;
        data.push(SemanticToken {
            delta_line,
            delta_start: if delta_line == 0 {
                start.character - previous.character
            } else {
                start.character
            },
            length: end.character - start.character,
            token_type,
            token_modifiers_bitset: modifiers,
        });
        previous = start;
    }
    SemanticTokens {
        result_id: None,
        data,
    }
}

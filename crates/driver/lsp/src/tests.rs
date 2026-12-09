use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use diagnostics::Diagnostic;
use diagnostics::fix::Fix;
use lsp_server::Connection;
use lsp_server::Message;
use lsp_server::Notification;
use lsp_server::Request;
use lsp_server::RequestId;
use lsp_server::Response;
use lsp_types::CompletionItem;
use lsp_types::CompletionTextEdit;
use lsp_types::DiagnosticSeverity;
use lsp_types::NumberOrString;
use lsp_types::Position;
use lsp_types::PublishDiagnosticsParams;
use lsp_types::Url;
use machine::Machine;
use serde_json::json;
use source::Origin;
use source::Owner;
use source::SourceFile;
use source::SourceMap;
use source::Span;
use test_programs::Asked;
use test_programs::Mark;
use test_programs::Mode;
use test_programs::Question;
use test_programs::TestProgram;
use token::TokenKind;
use tree::ast;

use crate::DEBOUNCE;
use crate::HeldText;
use crate::convert::TOKEN_TYPES;
use crate::convert::lsp_diagnostics;
use crate::convert::position;
use crate::serve_connection;
use crate::server::Server;

/// The request params of the place of `uri`'s `text` at the `nth` `needle`:
/// at the character it underlines with U+0332, else at its start.
/// `"x - -̲1.0"` is the second `-`.
fn place(uri: &Url, text: &str, needle: &str, nth: usize) -> serde_json::Value {
    const UNDERLINE: char = '\u{332}';
    let underlined = needle.find(UNDERLINE).map_or(0, |mark| {
        needle[..mark].char_indices().last().map_or(0, |(at, _)| at)
    });
    let found = needle.replace(UNDERLINE, "");
    let start = text
        .match_indices(&found)
        .nth(nth)
        .unwrap_or_else(|| panic!("no {nth} {found:?}"))
        .0;
    let position = position(&SourceFile::new("t.peep", text), start + underlined);
    json!({ "textDocument": { "uri": uri }, "position": position })
}

/// A file named from the root, as an editor names files; on Windows that
/// needs a drive.
#[cfg(unix)]
const MAIN_FILE: &str = "/app/main.peep";
#[cfg(windows)]
const MAIN_FILE: &str = "C:/app/main.peep";

/// LSP counts lines and columns from 0, the compiler from 1.
#[test]
fn positions_count_from_zero() {
    let file = SourceFile::new("t.peep", "a\nçd𝄞x");
    assert_eq!(position(&file, 0), Position::new(0, 0));
    assert_eq!(position(&file, 9), Position::new(1, 4));
}

#[test]
fn converts_labels_and_notes() {
    let file = Arc::new(SourceFile::new(MAIN_FILE, "let x = 1;\nx = 2;\n"));
    let diagnostic = Diagnostic::new(diagnostics::UNREACHABLE_CODE, "unreachable code")
        .label(&file, Span::new(11, 16), "this never runs")
        .label(&file, Span::new(4, 5), "declared here")
        .label(&file, Span::new(4, 5), "")
        .label(&file, Span::new(4, 5), "used later here")
        .note("a note")
        .help("a help line", Vec::new());
    let converted = lsp_diagnostics(
        &diagnostic,
        &SourceMap::new(Vec::new()),
        &HashMap::new(),
        true,
    );
    let [converted, hint] = converted.as_slice() else {
        panic!("one diagnostic and one hint: {converted:?}");
    };
    assert_eq!(converted.range.start, Position::new(1, 0));
    assert_eq!(converted.range.end, Position::new(1, 5));
    assert_eq!(converted.severity, Some(DiagnosticSeverity::WARNING));
    assert_eq!(
        converted.code,
        Some(NumberOrString::String("W0001".to_string()))
    );
    assert_eq!(
        converted.message,
        "unreachable code\nthis never runs\nnote: a note\nhelp: a help line"
    );
    let related = converted.related_information.as_ref().unwrap();
    assert_eq!(related.len(), 1, "labels on one span are one entry");
    assert_eq!(related[0].message, "declared here, used later here");
    assert_eq!(hint.severity, Some(DiagnosticSeverity::HINT));
    let shown = (&hint.message, hint.range);
    assert_eq!(shown, (&related[0].message, related[0].location.range));
    assert_eq!(
        (&hint.code, &hint.source),
        (&converted.code, &converted.source)
    );
    let back = &hint.related_information.as_ref().unwrap()[0];
    assert_eq!(
        back.location.range, converted.range,
        "points back to the error"
    );
    assert_eq!(related[0].location.range.start, Position::new(0, 4));
    assert_eq!(
        related[0].location.uri,
        Url::from_file_path(MAIN_FILE).unwrap()
    );
}

/// A help line's fixes are published in the diagnostic's `data` and come
/// back as one quick fix when the editor asks for code actions there,
/// versioned when the editor takes that.
#[test]
fn help_fixes_become_quick_fixes() {
    let file = Arc::new(SourceFile::new(MAIN_FILE, "let a = cout;\n"));
    let at = Span::new(8, 12);
    let fix = Fix {
        at: Origin {
            owner: Owner::File(file.clone()),
            span: at,
        },
        new_text: "count".to_string(),
    };
    let diagnostic = Diagnostic::new(diagnostics::UNDEFINED_NAME, "unknown name `cout`")
        .label(&file, at, "")
        .guess("did you mean `count`?", vec![fix])
        .help("a help line without a fix", Vec::new());
    let open = HeldText {
        text: file.text.clone(),
        version: Some(7),
    };
    let texts = HashMap::from([(PathBuf::from(MAIN_FILE), open)]);
    let published =
        lsp_diagnostics(&diagnostic, &SourceMap::new(Vec::new()), &texts, true).remove(0);
    let uri = Url::from_file_path(MAIN_FILE).unwrap();
    let params = json!({
        "textDocument": { "uri": uri },
        "range": published.range,
        "context": { "diagnostics": [published] },
    });
    let server = started(Path::new("no-libraries"), versioned_edits());
    let Response { result, error, .. } =
        server.answer_code_actions(RequestId::from(1), params.clone());
    assert!(error.is_none(), "{error:?}");
    let result = result.unwrap();
    let document = &result[0]["edit"]["documentChanges"][0];
    assert_eq!(document["textDocument"]["uri"], uri.as_str());
    assert_eq!(document["textDocument"]["version"], 7, "made for this text");
    let edits = &document["edits"];
    assert_eq!(result.as_array().map(Vec::len), Some(1));
    assert_eq!(result[0]["title"], "did you mean `count`?");
    assert_eq!(result[0]["kind"], "quickfix");
    assert_eq!(result[0]["isPreferred"], false, "a guess");
    assert_eq!(result[0]["diagnostics"][0]["message"], published.message);
    assert_eq!(
        edits,
        &json!([{ "range": { "start": { "line": 0, "character": 8 }, "end": { "line": 0, "character": 12 } }, "newText": "count" }])
    );
    // An editor that takes no versioned edits gets none for text not
    // checked, as this file is not; else it gets them in `changes`.
    let unchecked = started(Path::new("no-libraries"), json!({}));
    let refused = unchecked.answer_code_actions(RequestId::from(2), params);
    assert_eq!(refused.result, Some(json!([])));
    let unversioned =
        lsp_diagnostics(&diagnostic, &SourceMap::new(Vec::new()), &texts, false).remove(0);
    let edit = &unversioned.data.unwrap()[0]["edit"];
    assert_eq!(edit.get("documentChanges"), None);
    assert_eq!(&edit["changes"][uri.as_str()], edits);
    let plain = Diagnostic::new(diagnostics::UNDEFINED_NAME, "no help");
    let plain = lsp_diagnostics(&plain, &SourceMap::new(Vec::new()), &texts, true).remove(0);
    assert_eq!(plain.data, None, "nothing to fix, nothing in `data`");
}

/// Opening a file with an error publishes it; changing the open text to
/// fix it clears it, though the file on disk still has the error.
#[test]
fn publishes_and_clears_diagnostics() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("main.peep");
    let broken = "fn main() { a $ b; }\n";
    std::fs::write(&file, broken).unwrap();
    let uri = Url::from_file_path(&file).unwrap();

    let (server, client) = Connection::memory();
    let thread = std::thread::spawn(move || {
        serve_connection(server, Path::new("no-libraries"), Machine::host().unwrap()).unwrap();
    });
    let send = |message: Message| client.sender.send(message).unwrap();
    let request = |id: i32, method: &str, params: serde_json::Value| {
        Message::Request(Request::new(
            RequestId::from(id),
            method.to_string(),
            params,
        ))
    };
    let notification = |method: &str, params: serde_json::Value| {
        Message::Notification(Notification::new(method.to_string(), params))
    };
    let published = || match client.receiver.recv().unwrap() {
        Message::Notification(notification)
            if notification.method == "textDocument/publishDiagnostics" =>
        {
            serde_json::from_value::<PublishDiagnosticsParams>(notification.params).unwrap()
        }
        other => panic!("not a publish: {other:?}"),
    };

    send(request(1, "initialize", json!({ "capabilities": {} })));
    let Message::Response(response) = client.receiver.recv().unwrap() else {
        panic!("no initialize response");
    };
    let result = response.result.unwrap();
    assert_eq!(result["capabilities"]["textDocumentSync"], json!(1));
    send(notification("initialized", json!({})));

    let document = json!({ "uri": uri, "languageId": "peeper", "version": 1, "text": broken });
    send(notification(
        "textDocument/didOpen",
        json!({ "textDocument": document }),
    ));
    let opened = published();
    assert_eq!(opened.uri, uri);
    let first = &opened.diagnostics[0];
    assert_eq!(
        first.code,
        Some(NumberOrString::String("L0001".to_string()))
    );
    assert_eq!(first.range.start, Position::new(0, 14));

    // Three quick changes: one check, after the pause, of the last text.
    let change = |version: i32, text: &str| {
        let change = json!({
            "textDocument": { "uri": uri, "version": version },
            "contentChanges": [{ "text": text }],
        });
        notification("textDocument/didChange", change)
    };
    send(change(2, "fn main() { a $ }\n"));
    send(change(3, "fn main() { $ }\n"));
    send(change(4, "fn main() {}\n"));
    let typed = Instant::now();
    let changed = published();
    assert!(typed.elapsed() >= DEBOUNCE, "checked before the pause");
    assert_eq!(changed.uri, uri);
    assert!(changed.diagnostics.is_empty(), "{:?}", changed.diagnostics);
    let more = client.receiver.recv_timeout(Duration::from_millis(50));
    assert!(more.is_err(), "a second publish: {more:?}");

    send(request(2, "shutdown", serde_json::Value::Null));
    assert!(matches!(
        client.receiver.recv().unwrap(),
        Message::Response(_)
    ));
    send(notification("exit", serde_json::Value::Null));
    thread.join().unwrap();
}

/// Asked for `source.fixAll` only, as on save, the server answers the
/// open file's sure fixes as one action made for its version, and no
/// quick fix, though the diagnostics it names carry the `count` guess.
#[test]
fn fixes_all_sure_problems() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-fix-all-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("main.peep");
    let text = "fn main() {\n    let count = 1\n    let a = cout\n}\n";
    std::fs::write(&file, text).unwrap();
    let uri = Url::from_file_path(&file).unwrap();
    let mut server = started(Path::new("no-libraries"), versioned_edits());
    let document = json!({ "uri": uri, "languageId": "peeper", "version": 3, "text": text });
    let open = json!({ "textDocument": document });
    let open = Notification::new("textDocument/didOpen".to_string(), open);
    let Some(Message::Notification(published)) = server.receive(open.into()).pop() else {
        panic!("the open did not publish");
    };
    let published: PublishDiagnosticsParams = serde_json::from_value(published.params).unwrap();
    assert_eq!(published.diagnostics.len(), 3, "two `;` and `cout`");
    let params = json!({
        "textDocument": { "uri": uri },
        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 4, "character": 0 } },
        "context": { "diagnostics": published.diagnostics, "only": ["source.fixAll"] },
    });
    let ask = Request::new(
        RequestId::from(1),
        "textDocument/codeAction".to_string(),
        params,
    );
    let result = server.answer_request(ask).result.unwrap();
    assert_eq!(result.as_array().map(Vec::len), Some(1), "{result}");
    assert_eq!(result[0]["kind"], "source.fixAll");
    let document = &result[0]["edit"]["documentChanges"][0];
    assert_eq!(document["textDocument"]["version"], 3);
    let inserted: Vec<&serde_json::Value> = document["edits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edit| &edit["newText"])
        .collect();
    assert_eq!(inserted, [";", ";"], "the two `;`, not `count`");
}

/// A change only waits; a save checks at once, before `notification`
/// returns, and its file is no longer pending.
#[test]
fn a_save_checks_at_once() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-save-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("main.peep");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let uri = Url::from_file_path(&file).unwrap();
    let mut server = started(Path::new("no-libraries"), versioned_edits());
    let change = json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "fn main() { a $ b; }\n" }],
    });
    let change = Notification::new("textDocument/didChange".to_string(), change);
    assert!(
        server.receive(change.into()).is_empty(),
        "a change was checked at once"
    );
    assert!(server.deadline.is_some());
    let save = json!({ "textDocument": { "uri": uri } });
    let save = Notification::new("textDocument/didSave".to_string(), save);
    let Some(Message::Notification(published)) = server.receive(save.into()).pop() else {
        panic!("the save did not publish at once");
    };
    let published: PublishDiagnosticsParams = serde_json::from_value(published.params).unwrap();
    assert_eq!(
        published.diagnostics.len(),
        1,
        "{:?}",
        published.diagnostics
    );
    assert!(server.pending.is_empty());
}

/// Saving the caller verifies a closed dependency even when an atomic
/// replacement keeps its settled stamp. Unchanged dependencies keep their trees.
#[test]
fn a_save_verifies_closed_dependencies() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-refresh-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    let src = folder.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        folder.join("peeper.toml"),
        "name = \"app\"\nbuild = \"program\"\n",
    )
    .unwrap();
    let main = src.join("main.peep");
    let answer = src.join("answer.peep");
    let stable = src.join("stable.peep");
    let text = "import \"app:answer\";\nimport \"app:stable\";\nfn main() { let a = answer::Answer; let b = stable::Stable; }\n";
    std::fs::write(&main, text).unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(60);
    let settled = |file: &Path, text: &str| {
        let mut file = std::fs::File::create(file).unwrap();
        std::io::Write::write_all(&mut file, text.as_bytes()).unwrap();
        file.set_modified(old).unwrap();
    };
    settled(&answer, "const Answer: i32 = 42;\n");
    settled(&stable, "const Stable: i32 = 10;\n");
    let uri = Url::from_file_path(&main).unwrap();
    let mut server = started(Path::new("no-libraries"), versioned_edits());
    let notify = |server: &mut Server, method: &str, params: serde_json::Value| {
        server.receive(Notification::new(method.to_string(), params).into());
    };
    let hover = |server: &Server, needle: &str, expected: &str| {
        let params = place(&uri, text, needle, 0);
        let request = Request::new(RequestId::from(1), "textDocument/hover".to_string(), params);
        let Response { result, error, .. } = server.answer_request(request);
        assert!(error.is_none(), "{error:?}");
        let shown = result.unwrap();
        let shown = shown["contents"]["value"].as_str().unwrap();
        assert!(shown.contains(expected), "{shown}");
    };
    let stable_tree = |server: &Server| {
        let program = server.checked[&folder].program.as_ref().unwrap();
        Arc::clone(&program.module_of(&stable).unwrap().ast)
    };
    let open = json!({ "textDocument": { "uri": uri, "languageId": "peeper", "version": 1, "text": text } });
    notify(&mut server, "textDocument/didOpen", open);
    hover(&server, "Answer", "const Answer: i32 = 42");
    let original = stable_tree(&server);

    let replacement = src.join("answer.tmp");
    settled(&replacement, "const Answer: i32 = 84;\n");
    let stamp = |file: &Path| {
        let metadata = std::fs::metadata(file).unwrap();
        (metadata.modified().unwrap(), metadata.len())
    };
    assert_eq!(stamp(&answer), stamp(&replacement));
    std::fs::rename(replacement, &answer).unwrap();
    let change = json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": format!("{text}// typed\n") }],
    });
    notify(&mut server, "textDocument/didChange", change);
    hover(&server, "Answer", "const Answer: i32 = 42"); // still pending
    server.check_pending();
    hover(&server, "Answer", "const Answer: i32 = 42"); // settled-stamp fast path
    notify(
        &mut server,
        "textDocument/didSave",
        json!({ "textDocument": { "uri": uri } }),
    );
    hover(&server, "Answer", "const Answer: i32 = 84");
    hover(&server, "Stable", "const Stable: i32 = 10");
    assert!(Arc::ptr_eq(&original, &stable_tree(&server)));
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Hover and go to definition read the editor's text, though a change
/// waits to be checked: the first hover over a name the change added shows
/// its type.
#[test]
fn hover_reads_text_not_checked_yet() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-unchecked-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("main.peep");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let uri = Url::from_file_path(&file).unwrap();
    let mut server = started(Path::new("no-libraries"), versioned_edits());
    let open = json!({ "textDocument": { "uri": uri, "languageId": "peeper", "version": 1, "text": "fn main() {}\n" } });
    let open = Notification::new("textDocument/didOpen".to_string(), open);
    server.receive(open.into());
    let text = "fn main() {\n    let count: i64 = 2;\n}\n";
    let change = json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": text }],
    });
    let change = Notification::new("textDocument/didChange".to_string(), change);
    server.receive(change.into());
    assert!(!server.pending.is_empty(), "the change was checked");
    let ask = |method: &str| {
        let params = place(&uri, text, "count", 0);
        let request = Request::new(RequestId::from(1), method.to_string(), params);
        let Response { result, error, .. } = server.answer_request(request);
        assert!(error.is_none(), "{error:?}");
        result.unwrap()
    };
    let hover = ask("textDocument/hover");
    let shown = hover["contents"]["value"].as_str().unwrap();
    assert!(shown.starts_with("```peeper\ncount: i64\n```"), "{shown}");
    assert_eq!(ask("textDocument/definition")["range"]["start"]["line"], 1);
    _ = std::fs::remove_dir_all(&folder);
}

/// Answers from kept facts wait for the compile of a change: semantic
/// tokens are null, so the editor keeps its colors, and a rename, whose
/// places would be the old text's, is refused. The compile then asks the
/// editor to ask for tokens again, once, and they hold the new text's
/// names.
#[test]
fn kept_fact_answers_wait_for_the_compile() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-tokens-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("main.peep");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let uri = Url::from_file_path(&file).unwrap();
    let capabilities = json!({
        "workspace": { "workspaceEdit": { "documentChanges": true }, "semanticTokens": { "refreshSupport": true } },
    });
    let mut server = started(Path::new("no-libraries"), capabilities);
    let open = json!({ "textDocument": { "uri": uri, "languageId": "peeper", "version": 1, "text": "fn main() {}\n" } });
    let open = Notification::new("textDocument/didOpen".to_string(), open);
    server.receive(open.into());
    let tokens = |server: &Server| {
        let params = json!({ "textDocument": { "uri": uri } });
        let method = "textDocument/semanticTokens/full".to_string();
        let request = Request::new(RequestId::from(1), method, params);
        let Response { result, error, .. } = server.answer_request(request);
        assert!(error.is_none(), "{error:?}");
        result.unwrap()
    };
    let rename = |server: &Server| {
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": 0, "character": 4 },
            "newName": "start",
        });
        let request = Request::new(
            RequestId::from(1),
            "textDocument/rename".to_string(),
            params,
        );
        server.answer_request(request).error
    };
    let token_count = |tokens: serde_json::Value| tokens["data"].as_array().unwrap().len() / 5;
    assert_eq!(token_count(tokens(&server)), 1, "`main`");
    assert!(rename(&server).is_none(), "the compiled text renames");
    let change = json!({
        "textDocument": { "uri": uri, "version": 2 },
        "contentChanges": [{ "text": "fn main() {\n    let count: i64 = 2;\n}\n" }],
    });
    let change = Notification::new("textDocument/didChange".to_string(), change);
    let sent = server.receive(change.into());
    assert_eq!(
        tokens(&server),
        json!(null),
        "the change is not compiled yet"
    );
    let refused = rename(&server).expect("a rename of old places is refused");
    assert!(
        refused.message.contains("changed since the last check"),
        "{}",
        refused.message
    );
    let refreshes = |sent: Vec<Message>| {
        let refreshes = sent.iter().filter(|message| {
            matches!(message, Message::Request(request) if request.method == "workspace/semanticTokens/refresh")
        });
        refreshes.count()
    };
    assert_eq!(refreshes(sent), 0);
    assert_eq!(refreshes(server.check_pending()), 1);
    assert_eq!(token_count(tokens(&server)), 3, "`main`, `count` and `i64`");
    _ = std::fs::remove_dir_all(&folder);
}

/// Names across modules after edits (what each answers is
/// `test_programs/editor/names_across_modules`). After an edit of `main`
/// only, `utils` is reused and `Limit` keeps its value. After an edit that
/// moves `Add` but leaves `utils`' declarations as they were, `main` is
/// reused, and its use of `Add` still finds where `Add` is now. After an
/// edit of only `Twice`'s body, `BIG`, which ran it, has its new value.
#[test]
fn names_across_modules_after_edits() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-modules-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(folder.join("src")).unwrap();
    std::fs::write(
        folder.join("peeper.toml"),
        "name = \"app\"\nbuild = \"program\"\n",
    )
    .unwrap();
    let utils = "fn Add(a: i32, b: i32) -> i32 { return a + b; }\n#[extern(\"cap\")] fn Cap() -> u8;\n/// The cap.\nconst Limit: u8 = 200;\nfn Twice(n: i32) -> i32 { return n * 2; }\nconst Ratio: f32 = 0.1;\nconst Broken: i32 = true;\nstruct Spot { x: i32 }\nfn Spot::Get(&self) -> i32 { return self.x; }\nfn Spot::raw(&self) -> i32 { return self.x; }\n";
    let main = "import \"app:utils\";
fn main(count: i64) {
    let mut total = count;
    total = 2;
    let sum = utils::Add(1, 2);
    let wide = utils::Limit;
    let wrong: bool = total;
    const DOUBLE = 2 * 21;
    let ratio = utils::Ratio;
    let broken = utils::Broken;
}
const BIG = utils::Twice(21);
struct Holder { place: utils::Spot }
const NAME: &str = \"Ada\";
";
    let (main_file, utils_file) = (folder.join("src/main.peep"), folder.join("src/utils.peep"));
    std::fs::write(&main_file, main).unwrap();
    std::fs::write(&utils_file, utils).unwrap();
    let mut server = started(Path::new("no-libraries"), versioned_edits());
    let notify = |server: &mut Server, method: &str, params: serde_json::Value| {
        server.receive(Notification::new(method.to_string(), params).into());
    };
    let open = |file: &Path, text: &str| {
        let uri = Url::from_file_path(file).unwrap();
        json!({ "textDocument": { "uri": uri, "languageId": "peeper", "version": 1, "text": text } })
    };
    notify(&mut server, "textDocument/didOpen", open(&main_file, main));
    let main_uri = Url::from_file_path(&main_file).unwrap();
    let ask = |server: &Server, method: &str, needle: &str, nth: usize| {
        let params = place(&main_uri, main, needle, nth);
        let request = Request::new(RequestId::from(1), method.to_string(), params);
        let Response { result, error, .. } = server.answer_request(request);
        assert!(error.is_none(), "{error:?}");
        result.unwrap()
    };
    let hover = |server: &Server, needle: &str, nth: usize| {
        ask(server, "textDocument/hover", needle, nth)["contents"]["value"].clone()
    };
    // Where the name is declared: its file's name and line.
    let declared = |server: &Server, needle: &str, nth: usize| {
        let found = ask(server, "textDocument/definition", needle, nth);
        let uri: Url = serde_json::from_value(found["uri"].clone()).unwrap();
        let file = uri.to_file_path().unwrap();
        let name = file.file_name().unwrap().to_str().unwrap().to_string();
        (name, found["range"]["start"]["line"].clone())
    };
    let limit =
        "```peeper\nconst Limit: u8 = 200\n```\n\n---\n\n*in* `app:utils` *· line 4*\n\nThe cap.\n";
    let big = |value: &str| {
        format!(
            "```peeper\nconst BIG: i32 = {value}\n\n// from\nutils::Twice(21)\n```\n\n---\n\n*in* `app:main` *· line 12*\n"
        )
    };
    let i64_hover = "```peeper\ni64\n```\n\n---\n\nA signed 64-bit integer: from `-9223372036854775808` to `9223372036854775807`.\n";
    assert_eq!(hover(&server, "BIG", 0), json!(big("42")));
    let edited = format!("{main}// edited\n");
    notify(
        &mut server,
        "textDocument/didOpen",
        open(&main_file, &edited),
    );
    let checked = server.checked.values().next().unwrap();
    let program = checked.program.as_ref().unwrap();
    let utils_reused = (checked.results.reused()).any(|definition| {
        let file = &program.modules[definition.module.index()].ast.file;
        file.path.ends_with("utils.peep")
    });
    assert!(utils_reused);
    assert_eq!(hover(&server, "Limit", 0), json!(limit));

    let moved = format!("// moved down\n{utils}");
    notify(
        &mut server,
        "textDocument/didOpen",
        open(&utils_file, &moved),
    );
    assert_eq!(
        declared(&server, "Add", 0),
        ("utils.peep".to_string(), json!(1))
    );
    assert_eq!(hover(&server, "i64", 0), json!(i64_hover), "`main` reused");
    // A `const` in a body shifts the arena index of the declarations after
    // it, but `main` is still reused and `Limit` is still `Limit`.
    let with_const = utils.replace("{ return", "{ const K = 1; return");
    notify(
        &mut server,
        "textDocument/didOpen",
        open(&utils_file, &with_const),
    );
    assert_eq!(
        declared(&server, "Limit", 0),
        ("utils.peep".to_string(), json!(3))
    );
    assert!(
        hover(&server, "Limit", 0)
            .as_str()
            .unwrap()
            .contains("const Limit")
    );
    let tripled = with_const.replace("n * 2", "n * 3");
    notify(
        &mut server,
        "textDocument/didOpen",
        open(&utils_file, &tripled),
    );
    assert_eq!(hover(&server, "BIG", 0), json!(big("63")));
}

/// A function with a `const` parameter is built only as its copies; the
/// editor's answers on its text (`test_programs/editor/const_parameter_names`)
/// stay the same when `main`, which makes the copies, is reused and its
/// module is checked again alone, and when `main` makes no copy at all.
#[test]
fn names_in_a_function_with_const_parameters_stay_after_edits() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-copies-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(folder.join("src")).unwrap();
    std::fs::write(
        folder.join("peeper.toml"),
        "name = \"app\"\nbuild = \"program\"\n",
    )
    .unwrap();
    let utils = "fn Small() -> i32 { return 1; }
fn Large() -> i32 { return 2; }
const Limit: i32 = 3;
fn Pick(const N: usize, value: i32) -> i32 {
    let kept = value;
    if N == 0 { return Small() + kept; } else { return Large() + Limit; }
}
fn Unused(const T: type, given: T) -> T {
    let mut held = given;
    return Pick(0, Small()) as T;
}
fn Keep<T>(kept: &T, rest: ...i32) -> &T in kept { return kept; }
fn Caller() -> i32 { let one = Pick(0, 1); return Keep(&one, 2).*; }
fn Positive(const N: usize) -> bool { return N > 0; }
fn Sized(const T: type, const N: usize) -> bool { return true; }
fn Fits<Item>(value: Item, const COUNT: usize) -> Item
where
    Item: Sized(8),
    COUNT: Positive
{
    let copied: Item = value;
    return copied;
}
fn Above<T>(const n: T) -> bool { return n > 0; }
fn Calls() -> bool { return Above(5); }
";
    let main = "import \"app:utils\";
fn main() {
    let total = utils::Pick(0, 1) + utils::Pick(1, 1) + utils::Pick(2, 1);
}
";
    let (main_file, utils_file) = (folder.join("src/main.peep"), folder.join("src/utils.peep"));
    std::fs::write(&main_file, main).unwrap();
    std::fs::write(&utils_file, utils).unwrap();
    let mut server = started(Path::new("no-libraries"), versioned_edits());
    let notify = |server: &mut Server, method: &str, file: &Path, text: &str| {
        let uri = Url::from_file_path(file).unwrap();
        let document = json!({ "uri": uri, "languageId": "peeper", "version": 1, "text": text });
        let params = match method {
            "textDocument/didOpen" => json!({ "textDocument": document }),
            _ => json!({ "textDocument": document, "contentChanges": [{ "text": text }] }),
        };
        let notification = Notification::new(method.to_string(), params);
        server.receive(notification.into());
        server.check_pending();
    };
    let hover = |server: &Server, text: &str, needle: &str, nth: usize| {
        let params = place(
            &Url::from_file_path(&utils_file).unwrap(),
            text,
            needle,
            nth,
        );
        let request = Request::new(RequestId::from(1), "textDocument/hover".to_string(), params);
        let Response { result, error, .. } = server.answer_request(request);
        assert!(error.is_none(), "{error:?}");
        result.unwrap()["contents"]["value"].clone()
    };
    // A name of each branch, a module constant, variables, calls that make
    // copies or none, type parameters and names after `where`.
    let asked = [
        ("Small", 1),
        ("Large", 1),
        ("Limit", 1),
        ("kept", 1),
        ("Small", 2),
        ("Pick", 1),
        ("Pick", 2),
        ("Above", 1),
        ("Keep", 1),
        ("Keep", 0),
        ("given", 1),
        ("held", 0),
        ("Item", 3),
        ("Item", 4),
        ("Sized", 1),
        ("Positive", 1),
        ("COUNT", 1),
    ];
    let answers =
        |server: &Server, text: &str| asked.map(|(needle, nth)| hover(server, text, needle, nth));
    notify(&mut server, "textDocument/didOpen", &main_file, main);
    notify(&mut server, "textDocument/didOpen", &utils_file, utils);
    let before = answers(&server, utils);
    assert!(before.iter().all(|answer| answer.is_string()), "{before:?}");
    notify(
        &mut server,
        "textDocument/didChange",
        &main_file,
        "fn main() {}\n",
    );
    assert_eq!(answers(&server, utils), before);
    let edited = utils.replace("return 1;", "return 10;");
    notify(&mut server, "textDocument/didChange", &utils_file, &edited);
    assert_eq!(answers(&server, &edited), before);
    // What a body with no type for its `T` reports is not shown.
    let checked = &server.checked[&folder];
    let program = checked.program.as_ref().expect("the folder was loaded");
    assert!(compile::reported(program, &checked.results).is_empty());
}

/// A file the project's entry does not import is checked while it is open.
#[test]
fn checks_an_open_file_nothing_imports() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-unimported-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(folder.join("src")).unwrap();
    std::fs::write(
        folder.join("peeper.toml"),
        "name = \"app\"\nbuild = \"program\"\n",
    )
    .unwrap();
    std::fs::write(folder.join("src/main.peep"), "fn main() {}\n").unwrap();
    let unused = folder.join("src/unused.peep");
    let text = "fn Broken() { let x: bool = 3; }\n";
    std::fs::write(&unused, text).unwrap();
    let uri = Url::from_file_path(&unused).unwrap();
    let mut server = started(Path::new("no-libraries"), versioned_edits());
    let document = json!({ "uri": uri, "languageId": "peeper", "version": 1, "text": text });
    let open = Notification::new(
        "textDocument/didOpen".to_string(),
        json!({ "textDocument": document }),
    );
    let Some(Message::Notification(published)) = server.receive(open.into()).pop() else {
        panic!("no publish");
    };
    let published: PublishDiagnosticsParams = serde_json::from_value(published.params).unwrap();
    assert_eq!(published.uri, uri);
    assert_eq!(
        published.diagnostics.len(),
        1,
        "{:?}",
        published.diagnostics
    );
    assert_eq!(
        published.diagnostics[0].code,
        Some(NumberOrString::String("T0001".to_string()))
    );
}

/// A file of a library is checked as part of it: a library has no entry, so
/// its check is kept by its folder, and its other files are checked too.
#[test]
fn checks_a_library_by_its_folder() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-library-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(folder.join("src")).unwrap();
    std::fs::write(
        folder.join("peeper.toml"),
        "name = \"tools\"\nbuild = \"lib\"\n",
    )
    .unwrap();
    let used = folder.join("src/used.peep");
    std::fs::write(&used, "fn Used() -> i32 { return 1; }\n").unwrap();
    let wrong = folder.join("src/wrong.peep");
    std::fs::write(&wrong, "fn Wrong() -> i32 { return true; }\n").unwrap();
    let mut server = started(Path::new("no-libraries"), versioned_edits());
    let text = std::fs::read_to_string(&used).unwrap();
    let uri = Url::from_file_path(&used).unwrap();
    let document = json!({ "uri": uri, "languageId": "peeper", "version": 1, "text": text });
    let open = Notification::new(
        "textDocument/didOpen".to_string(),
        json!({ "textDocument": document }),
    );
    let Some(Message::Notification(published)) = server.receive(open.into()).pop() else {
        panic!("no publish");
    };
    let published: PublishDiagnosticsParams = serde_json::from_value(published.params).unwrap();
    assert_eq!(published.uri, Url::from_file_path(&wrong).unwrap());
    assert_eq!(
        published.diagnostics.len(),
        1,
        "{:?}",
        published.diagnostics
    );
    assert_eq!(server.checked.keys().collect::<Vec<_>>(), [&folder]);
    // Made a program, it is kept by its folder still, and wrong.peep, which
    // it no longer loads, has its diagnostic cleared.
    std::fs::write(folder.join("peeper.toml"), "name = \"tools\"\n").unwrap();
    let main = folder.join("src/main.peep");
    std::fs::write(&main, "fn main() {}\n").unwrap();
    let save = Notification::new(
        "textDocument/didSave".to_string(),
        json!({ "textDocument": { "uri": uri } }),
    );
    let cleared = server.receive(save.into()).into_iter().any(|message| {
        let Message::Notification(published) = message else {
            return false;
        };
        let published: PublishDiagnosticsParams = serde_json::from_value(published.params).unwrap();
        published.uri == Url::from_file_path(&wrong).unwrap() && published.diagnostics.is_empty()
    });
    assert!(cleared, "wrong.peep keeps its diagnostic");
    assert_eq!(server.checked.keys().collect::<Vec<_>>(), [&folder]);
}

/// An open peeper.toml is read as typed, as an open source file is: with
/// none on disk, its folder is a project while the editor holds one, an
/// edit of its name is what the next check sees, and a name that gives no
/// project is reported on it.
#[test]
fn reads_an_open_manifest_as_typed() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-manifest-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(folder.join("src")).unwrap();
    let main = folder.join("src/main.peep");
    std::fs::write(&main, "import \"app:util\";\nfn main() { util::Help(); }\n").unwrap();
    std::fs::write(folder.join("src/util.peep"), "fn Help() {}\n").unwrap();
    let mut server = started(Path::new("no-libraries"), versioned_edits());
    let manifest = Url::from_file_path(folder.join("peeper.toml")).unwrap();
    let document =
        json!({ "uri": manifest, "languageId": "toml", "version": 1, "text": "name = \"app\"\n" });
    let open = Notification::new(
        "textDocument/didOpen".to_string(),
        json!({ "textDocument": document }),
    );
    assert!(
        server.receive(open.into()).is_empty(),
        "the import is found"
    );
    assert_eq!(server.checked.keys().collect::<Vec<_>>(), [&folder]);
    let change = json!({
        "textDocument": { "uri": manifest, "version": 2 },
        "contentChanges": [{ "text": "name = \"other\"\n" }],
    });
    server.receive(Notification::new("textDocument/didChange".to_string(), change).into());
    let Some(Message::Notification(published)) = server.check_pending().pop() else {
        panic!("the renamed project did not publish");
    };
    let published: PublishDiagnosticsParams = serde_json::from_value(published.params).unwrap();
    assert_eq!(published.uri, Url::from_file_path(&main).unwrap());
    assert_eq!(
        published.diagnostics[0].code,
        Some(NumberOrString::String("M0003".to_string())),
        "no package `app` in the project `other`"
    );
    // A name that is no package name gives no project: that is shown on
    // peeper.toml, and main.peep's diagnostic is cleared; a good name again
    // clears it.
    let mut edit = |version: i32, text: &str| {
        let change = json!({
            "textDocument": { "uri": manifest, "version": version },
            "contentChanges": [{ "text": text }],
        });
        server.receive(Notification::new("textDocument/didChange".to_string(), change).into());
        let sent = server.check_pending().into_iter().map(|message| {
            let Message::Notification(published) = message else {
                panic!("not a publish: {message:?}");
            };
            serde_json::from_value::<PublishDiagnosticsParams>(published.params).unwrap()
        });
        sent.map(|published| (published.uri, published.diagnostics))
            .collect::<HashMap<_, _>>()
    };
    let bad = edit(3, "name = \"my-app\"\n");
    let [problem] = bad[&manifest].as_slice() else {
        panic!("{bad:?}");
    };
    assert_eq!(
        problem.code,
        Some(NumberOrString::String("M0007".to_string()))
    );
    assert!(
        problem.message.contains("name must start with a letter"),
        "{}",
        problem.message
    );
    assert_eq!(problem.range.start, Position::new(0, 0));
    assert_eq!(bad[&Url::from_file_path(&main).unwrap()], []);
    let fixed = edit(4, "name = \"app\"\n");
    assert_eq!(fixed[&manifest], [], "the fixed name clears it");
    _ = std::fs::remove_dir_all(&folder);
}

/// `peeper/run` runs the project its files make up, with no file open:
/// a failed build prints as the terminal does and does not start, a
/// warning stays apart from what the program prints, the output keeps the
/// order it was written in, and a library says it has no `main`.
#[test]
fn runs_the_files_it_is_given() {
    let libraries = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../_builtin_library");
    let server = started(&libraries, json!({}));
    let run = |manifest: &str, main: &str| {
        let files = json!({ "peeper.toml": manifest, "src/main.peep": main });
        let method = "peeper/run".to_string();
        let request = Request::new(RequestId::from(1), method, json!({ "files": files }));
        let Response { result, error, .. } = server.answer_request(request);
        assert!(error.is_none(), "{error:?}");
        result.unwrap()
    };
    // The text, with the codes that color it taken out.
    let plain = |colored: &serde_json::Value| {
        let colored = colored.as_str().expect("diagnostics are text");
        let mut parts = colored.split('\u{1b}');
        let first = parts.next().unwrap_or_default().to_string();
        parts.fold(first, |text, part| {
            text + part.split_once('m').map_or(part, |(_, rest)| rest)
        })
    };
    let program = "name = \"playground\"\n";

    let failed = run(
        program,
        "fn main() {\n    let total: i32 = true;\n    println(total);\n}\n",
    );
    let expected = "[T0001]: mismatched types: expected `i32`, found `bool`\n  \
        --> src/main.peep:2:22\n  | \n1 | fn main() {\n2 |     let total: i32 = true;\n  \
        |                      ^^^^\n  | \n  \
        = help: add `as i32` to convert, which can change the value\n  | \n\
        2 |     let total: i32 = true as i32;\n\nCompilation failed with 1 error(s)\n";
    assert_eq!(plain(&failed["diagnostics"]), expected);
    assert_eq!(failed["run"], json!(null));

    let warned = run(
        program,
        "fn main() {\n    println(1);\n    return;\n    println(2);\n}\n",
    );
    assert!(plain(&warned["diagnostics"]).contains("Compilation succeeded with 1 warning(s)"));
    assert_eq!(
        warned["run"],
        json!({ "output": [{ "stream": "stdout", "text": "1\n" }], "exit_code": 0 })
    );

    let streams = "import \"core:global\";\nfn main() {\n    \
        unsafe global::Write(global::Stderr, c\"a\", 1);\n    println(1);\n    println(2);\n    \
        unsafe global::Write(global::Stderr, c\"b\", 1);\n}\n";
    let expected = json!([
        { "stream": "stderr", "text": "a" },
        { "stream": "stdout", "text": "1\n2\n" },
        { "stream": "stderr", "text": "b" },
    ]);
    assert_eq!(run(program, streams)["run"]["output"], expected);

    let library = run("name = \"playground\"\nbuild = \"lib\"\n", "fn main() {}\n");
    let message =
        "`playground` is a library (`build = \"lib\"`), so it has no `main` to build or run";
    assert_eq!(library, json!({ "diagnostics": message, "run": null }));
}

/// Completion writes a generic call with the type arguments it cannot
/// infer, as a snippet: each call written at the end of `main` completes
/// the name with the snippet given, or with none.
#[test]
fn completes_generic_calls_with_what_they_cannot_infer() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-generic-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let uri = Url::from_file_path(folder.join("main.peep")).unwrap();
    let snippets = json!({ "textDocument": { "completion": { "completionItem": { "snippetSupport": true } } } });
    let mut server = started(Path::new("no-libraries"), snippets);
    let mut complete = |typed: &str, name: &str| {
        let text = format!(
            "struct Box<T> {{ value: T }}\n\
            type Small = Box<u8>;\n\
            fn Keep<T>(x: T) -> T {{ return x; }}\n\
            fn Pick<T>(x: i32) -> i32 {{ return x; }}\n\
            fn Mixed<T, U>(x: T) -> T {{ return x; }}\n\
            fn Box<T>::Tag() -> i32 {{ return 9; }}\n\
            fn Box<T>::Choose<U>(x: T) -> T {{ return x; }}\n\
            fn main() {{\n    {typed};\n}}\n\
            fn Box<T>::New(x: T) -> Box<T> {{ return .{{ value = x }}; }}\n\
            fn Box<T>::Inferred<U>(&self, x: U) -> T {{ return self.value; }}\n\
            fn Box<T>::Explicit<U>(&self, x: i32) -> T {{ return self.value; }}\n\
            fn Tail<T>(items: ...T) -> i32 {{ return 0; }}\n\
            fn Const<T>(const x: T) -> T {{ return x; }}\n"
        );
        let document = json!({ "uri": uri, "languageId": "peeper", "version": 1, "text": text });
        let open = json!({ "textDocument": document });
        server.receive(Notification::new("textDocument/didOpen".to_string(), open).into());
        let at = json!({
            "textDocument": { "uri": uri },
            "position": { "line": 8, "character": 4 + typed.len() },
        });
        let request = Request::new(
            RequestId::from(1),
            "textDocument/completion".to_string(),
            at,
        );
        let Response { result, error, .. } = server.answer_request(request);
        assert!(error.is_none(), "{error:?}");
        let items: Vec<CompletionItem> = serde_json::from_value(result.unwrap()).unwrap();
        let item = items.into_iter().find(|item| item.label == name);
        item.unwrap_or_else(|| panic!("{typed}: no completion for {name}"))
    };
    let snippet = |item: &CompletionItem| match &item.text_edit {
        Some(CompletionTextEdit::Edit(edit)) if item.insert_text_format.is_some() => {
            Some(edit.new_text.clone())
        }
        _ => None,
    };
    let cases = [
        ("Ke", "Keep", Some("Keep(${1:x})$0")),
        ("Pi", "Pick", Some("Pick::<${1:T}>(${2:x})$0")),
        ("Mi", "Mixed", Some("Mixed::<${1:T}, ${2:U}>(${3:x})$0")),
        ("Small::Ta", "Tag", Some("Tag()$0")),
        ("Box::<u8>::Ta", "Tag", Some("Tag()$0")),
        (
            "Box::Ch",
            "Choose",
            Some("::<${1:T}>::Choose::<${2:U}>(${3:x})$0"),
        ),
        ("Small::Ch", "Choose", Some("Choose::<${1:U}>(${2:x})$0")),
        ("7 |> Ke", "Keep", Some("Keep()$0")),
        ("Ta", "Tail", Some("Tail::<${1:T}>()$0")),
        ("Co", "Const", Some("Const(${1:x})$0")),
        (
            "let b = Small::New(7); b.In",
            "Inferred",
            Some("Inferred(${1:x})$0"),
        ),
        ("let b = Small::New(7); b.Ex", "Explicit", None),
    ];
    for (typed, name, expected) in cases {
        let item = complete(typed, name);
        assert_eq!(snippet(&item).as_deref(), expected, "{typed}");
    }
    // The type arguments go before `::`, so the edit starts there.
    let tag = complete("Box::Ta", "Tag");
    assert_eq!(snippet(&tag).as_deref(), Some("::<${1:T}>::Tag()$0"));
    let Some(CompletionTextEdit::Edit(edit)) = &tag.text_edit else {
        panic!("no edit");
    };
    assert_eq!(edit.range.start, Position::new(8, 7));
    assert_eq!(tag.filter_text.as_deref(), Some("::Tag"));
    _ = std::fs::remove_dir_all(&folder);
}

/// A request answers only from a check of the text the editor has now:
/// not while an edit waits for its check, nor after an edit that could not
/// be loaded. An edit of a bundled library's module checks every program
/// holding it, so each answers with what the module now says.
#[test]
fn answers_only_from_the_current_text() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-current-{}", std::process::id()));
    _ = std::fs::remove_dir_all(&folder);
    let libraries = folder.join("libs");
    std::fs::create_dir_all(libraries.join("shared/src")).unwrap();
    let shared = "name = \"shared\"\nbuild = \"lib\"\n";
    std::fs::write(libraries.join("shared/peeper.toml"), shared).unwrap();
    let library = libraries.join("shared/src/values.peep");
    std::fs::write(&library, "const Value: i32 = 1;\n").unwrap();
    let uses = "import \"shared:values\";\nfn main() { let v = values::Value; }\n";
    // Two projects, each with a `main` using the library.
    let project = |name: &str| {
        let main = folder.join(name).join("src/main.peep");
        std::fs::create_dir_all(main.parent().unwrap()).unwrap();
        let manifest = format!("name = \"{name}\"\nbuild = \"program\"\n");
        std::fs::write(folder.join(name).join("peeper.toml"), manifest).unwrap();
        std::fs::write(&main, uses).unwrap();
        main
    };
    let (first, second) = (project("first"), project("second"));
    let mut server = started(&libraries, versioned_edits());
    let notify = |server: &mut Server, method: &str, file: &Path, text: &str| {
        let uri = Url::from_file_path(file).unwrap();
        let document = json!({ "uri": uri, "languageId": "peeper", "version": 1, "text": text });
        let params = match method {
            "textDocument/didOpen" => json!({ "textDocument": document }),
            _ => json!({ "textDocument": document, "contentChanges": [{ "text": text }] }),
        };
        let notification = Notification::new(method.to_string(), params);
        server.receive(notification.into());
    };
    // Hover on `Value` in `file`.
    let hover = |server: &Server, file: &Path| {
        let place = json!({
            "textDocument": { "uri": Url::from_file_path(file).unwrap() },
            "position": { "line": 1, "character": 30 },
        });
        let request = Request::new(RequestId::from(1), "textDocument/hover".to_string(), place);
        let Response { result, .. } = server.answer_request(request);
        result.unwrap()["contents"]["value"].clone()
    };
    notify(&mut server, "textDocument/didOpen", &first, uses);
    notify(&mut server, "textDocument/didOpen", &second, uses);
    let value = |value: &str| {
        let hover = format!(
            "```peeper\nconst Value: i32 = {value}\n```\n\n---\n\n*in* `shared:values` *· line 1*\n"
        );
        json!(hover)
    };
    assert_eq!(hover(&server, &second), value("1"));
    notify(
        &mut server,
        "textDocument/didOpen",
        &library,
        "const Value: i32 = 2;\n",
    );
    assert_eq!(hover(&server, &first), value("2"));
    assert_eq!(hover(&server, &second), value("2"), "both programs checked");
    let moved = format!("\n{uses}");
    notify(&mut server, "textDocument/didChange", &second, &moved);
    assert_eq!(
        hover(&server, &second),
        serde_json::Value::Null,
        "not checked yet"
    );
    server.check_pending();
    // A syntax hole is checked around: hover answers from the current text.
    let holed = format!("{uses}fn (\n");
    notify(&mut server, "textDocument/didOpen", &second, &holed);
    assert_eq!(hover(&server, &second), value("2"), "checked with a hole");
    // A missing module stops the check: nothing is answered from the last.
    let missing = uses.replace("shared:values", "shared:gone");
    notify(&mut server, "textDocument/didOpen", &second, &missing);
    assert_eq!(
        hover(&server, &second),
        serde_json::Value::Null,
        "not loaded"
    );
    notify(&mut server, "textDocument/didOpen", &second, uses);
    assert_eq!(hover(&server, &second), value("2"), "loaded again");

    // Both callers' text stays unchanged while the shared dependency drops
    // the constant and adds a broken import alongside a valid one.
    let helper = libraries.join("shared/src/helper.peep");
    std::fs::write(&helper, "fn Help() {}\n").unwrap();
    let broken = "import \"shared:helper\";\nimport \"shared:gone\";\n";
    notify(&mut server, "textDocument/didChange", &library, broken);
    for caller in [&first, &second] {
        assert_eq!(hover(&server, caller), json!(null), "bad edit is pending");
    }
    let sent = server.check_pending();
    for caller in [&first, &second] {
        assert_eq!(hover(&server, caller), json!(null), "latest load failed");
    }
    let published = |sent: Vec<Message>| {
        sent.into_iter().map(|message| {
            let Message::Notification(notification) = message else {
                panic!("not a diagnostic notification: {message:?}");
            };
            assert_eq!(notification.method, "textDocument/publishDiagnostics");
            serde_json::from_value::<PublishDiagnosticsParams>(notification.params).unwrap()
        })
    };
    let library_uri = Url::from_file_path(&library).unwrap();
    let expect_missing = |sent: Vec<Message>| {
        let diagnostics: Vec<_> = published(sent).collect();
        assert_eq!(
            diagnostics.len(),
            3,
            "the library and both dependent projects"
        );
        for publish in diagnostics {
            assert_eq!(publish.uri, library_uri);
            assert_eq!(publish.diagnostics.len(), 1);
            assert_eq!(
                publish.diagnostics[0].code,
                Some(NumberOrString::String("M0001".to_string()))
            );
        }
    };
    expect_missing(sent);
    // The helper is held only in the failed load, but its edit still
    // rechecks both callers.
    notify(
        &mut server,
        "textDocument/didChange",
        &helper,
        "fn Help() { }\n",
    );
    expect_missing(server.check_pending());
    notify(
        &mut server,
        "textDocument/didChange",
        &library,
        "const Value: i32 = 2;\n",
    );
    for caller in [&first, &second] {
        assert_eq!(hover(&server, caller), value("2"), "repair is pending");
    }
    let sent = server.check_pending();
    for caller in [&first, &second] {
        assert_eq!(hover(&server, caller), value("2"), "recovered load");
        let key = caller.parent().unwrap().parent().unwrap();
        let checked = &server.checked[key];
        let program = checked.program.as_ref().unwrap();
        assert!(checked.results.reused().any(|definition| {
            let file = &program.modules[definition.module.index()].ast.file;
            Path::new(&file.path) == caller
        }));
    }
    let cleared: Vec<_> = published(sent).collect();
    assert_eq!(cleared.len(), 3);
    for publish in cleared {
        assert_eq!(publish.uri, library_uri);
        assert!(publish.diagnostics.is_empty());
    }
}

/// What a name is written as, for the names hover gives nothing for yet,
/// sorted. The rest must all have a hover. A kind goes once each of its names
/// has one.
const KINDS_WITHOUT_HOVER: [&str; 3] = [
    "`len` of an array",        // goes when `len` is a free function
    "attribute",                // means nothing to look up: stays
    "member in a generic body", // only a copy knows its type
];

/// Which of `KINDS_WITHOUT_HOVER` each name of `tree` is written as, by its
/// span; a name of no such kind is left out.
fn kinds_without_hover(tree: &ast::Tree) -> HashMap<Span, &'static str> {
    let mut kinds = HashMap::new();
    let children = &tree.children;
    for attribute in children.attributes.ids() {
        kinds.insert(children.attributes[attribute].name.span, "attribute");
    }
    // The bodies of functions with a parameter that stands for a type,
    // which only their copies check whole.
    let generic_bodies: Vec<Span> = (tree.decls.ids())
        .filter_map(|declaration| match tree.decls[declaration] {
            ast::Decl::Function(function)
                if model::program::copy_parameters(tree, function.signature)
                    .flatten()
                    .next()
                    .is_some() =>
            {
                function.body.map(|body| tree.blocks.span(body))
            }
            _ => None,
        })
        .collect();
    let in_generic_body = |name: Span| {
        (generic_bodies.iter()).any(|body| body.start <= name.start && name.end <= body.end)
    };
    for expression in tree.exprs.ids() {
        let ast::Expr::Selector { field, .. } = tree.exprs[expression] else {
            continue;
        };
        if field.text(&tree.file) == "len" {
            kinds.insert(field.span, "`len` of an array");
        } else if in_generic_body(field.span) {
            kinds.insert(field.span, "member in a generic body");
        }
    }
    for value in children.field_values.ids() {
        let name = children.field_values[value].name.span;
        if in_generic_body(name) {
            kinds.insert(name, "member in a generic body");
        }
    }
    kinds
}

/// Each test program is checked as an editor opens it, file by file, and
/// hovered at each of its names, with no panic: only hover and definition
/// record facts, so nothing else checks what it does with them. In a program
/// without errors each name has a hover, but for `KINDS_WITHOUT_HOVER`.
#[test]
fn checks_and_hovers_every_test_program() {
    let projects = std::env::temp_dir().join(format!("peeper-lsp-programs-{}", std::process::id()));
    let libraries = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../_builtin_library");
    let mut panicked = Vec::new();
    let mut unexplained = Vec::new();
    let mut open_kinds = HashSet::new();
    for program in test_programs::all() {
        let folder = projects.join(&program.name);
        program.write_project(&folder);
        let check = || {
            let (server, _) = opened(&program, &folder, &libraries);
            for (name, _) in &program.sources {
                let path = project::canonical_path(&folder.join("src").join(name)).unwrap();
                let Some((checked, module)) = server.modules_of(&path).next() else {
                    assert!(program.has_errors(), "{path:?} was not checked");
                    continue;
                };
                let file = &module.ast.file;
                let kinds = kinds_without_hover(&module.ast);
                let (tokens, _) = lexer::scan(file);
                for token in tokens.iter().filter(|token| token.kind == TokenKind::Ident) {
                    let (line, column) = file.utf16_position(token.span.start as usize);
                    let programs = [checked.program.as_ref().unwrap()];
                    let hover =
                        editor::hover(&programs, &path, line, column, Machine::host().unwrap());
                    if hover.is_some() || program.has_errors() {
                        continue;
                    }
                    let written = file.slice(token.span);
                    match kinds.get(&token.span) {
                        Some(&kind) => _ = open_kinds.insert(kind),
                        None => unexplained.push(format!("{path:?}:{line}: {written}")),
                    }
                }
            }
        };
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(check)).is_err() {
            panicked.push(program.name);
        }
    }
    _ = std::fs::remove_dir_all(&projects);
    assert!(
        panicked.is_empty(),
        "the editor's check or hover panicked on {panicked:?}"
    );
    assert!(unexplained.is_empty(), "no hover: {unexplained:#?}");
    let mut open_kinds: Vec<&str> = open_kinds.into_iter().collect();
    open_kinds.sort_unstable();
    assert_eq!(open_kinds, KINDS_WITHOUT_HOVER, "a kind is closed or new");
}

/// A server with each file of `program`, written as a project in `folder`,
/// opened one by one, as an editor opens them, and what it sent.
fn opened(program: &TestProgram, folder: &Path, libraries: &Path) -> (Server, Vec<Message>) {
    let mut server = started(libraries, versioned_edits());
    let mut sent = Vec::new();
    for (file, text) in &program.sources {
        let uri = Url::from_file_path(folder.join("src").join(file)).unwrap();
        let document = json!({ "uri": uri, "languageId": "peeper", "version": 1, "text": text });
        let open = Notification::new(
            "textDocument/didOpen".to_string(),
            json!({ "textDocument": document }),
        );
        sent.extend(server.receive(open.into()));
        sent.extend(server.check_pending());
    }
    (server, sent)
}

/// A server started by an editor that said it can do `capabilities`, beside
/// the bundled libraries in `libraries`.
fn started(libraries: &Path, capabilities: serde_json::Value) -> Server {
    let packages = project::bundled_libraries(libraries).unwrap();
    let mut server = Server::new(Machine::host().unwrap(), packages, HashMap::new());
    let initialize = Request::new(
        RequestId::from(0),
        "initialize".to_string(),
        json!({ "capabilities": capabilities }),
    );
    server.receive(initialize.into());
    server
}

/// The capabilities of an editor that takes versioned edits.
fn versioned_edits() -> serde_json::Value {
    json!({ "workspace": { "workspaceEdit": { "documentChanges": true } } })
}

/// Every test program, opened as an editor opens it. One that the command
/// line checks shows each of its marked diagnostics at its line here too;
/// the answers to its `^` questions are its `.editor` file, which
/// `PEEPER_BLESS=1` rewrites.
#[test]
fn test_programs_in_the_editor() {
    let projects = std::env::temp_dir().join(format!("peeper-lsp-marked-{}", std::process::id()));
    let libraries = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../_builtin_library");
    let libraries_text = project::path_text(&project::canonical_path(&libraries).unwrap());
    let mut failures = Vec::new();
    let mut compared = 0;
    for program in test_programs::all() {
        let folder = projects.join(&program.name);
        program.write_project(&folder);
        let (server, sent) = opened(&program, &folder, &libraries);
        let folder_text = project::path_text(&project::canonical_path(&folder).unwrap());
        // As the command line writes paths: from the project's folder.
        let shown = |text: &str| {
            text.replace(&format!("{folder_text}/"), "")
                .replace(&libraries_text, "<libraries>")
        };
        let mut published = HashMap::new();
        for message in sent {
            if let Message::Notification(notification) = message
                && notification.method == "textDocument/publishDiagnostics"
            {
                let params: PublishDiagnosticsParams =
                    serde_json::from_value(notification.params).unwrap();
                published.insert(params.uri, params.diagnostics); // the last list counts
            }
        }
        if program.mode == Mode::Check && program.target.is_none() {
            let reported = published.iter().flat_map(|(uri, diagnostics)| {
                let path = shown(&project::path_text(&uri.to_file_path().unwrap()));
                let file = path.strip_prefix("src/").unwrap_or(&path).to_string();
                (diagnostics.iter())
                    .filter(|diagnostic| diagnostic.severity != Some(DiagnosticSeverity::HINT))
                    .map(move |diagnostic| {
                        let severity = match diagnostic.severity {
                            Some(DiagnosticSeverity::ERROR) => "error".to_string(),
                            Some(DiagnosticSeverity::WARNING) => "warning".to_string(),
                            other => format!("{other:?}"),
                        };
                        let Some(NumberOrString::String(code)) = &diagnostic.code else {
                            panic!("a diagnostic without a code: {diagnostic:?}");
                        };
                        let message = diagnostic.message.lines().next().unwrap_or_default();
                        Mark {
                            file: file.clone(),
                            line: diagnostic.range.start.line as usize + 1,
                            text: format!("{severity}[{code}]: {}", shown(message)),
                        }
                    })
            });
            let reported: Vec<Mark> = reported.collect();
            let marked: Vec<Mark> = (program.marks.iter())
                .filter(|mark| mark.is_diagnostic())
                .cloned()
                .collect();
            for problem in test_programs::mismatches(&marked, &reported) {
                failures.push(format!("{}: {problem}", program.name));
            }
            compared += 1;
        }
        let answers: String = (program.questions.iter())
            .map(|question| shown(&editor_answer(&server, &folder, question)))
            .collect();
        failures.extend(program.compare("editor", &answers));
    }
    _ = std::fs::remove_dir_all(&projects);
    assert!(compared > 0, "no checked test programs");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The server's answer to `question` about the program in `folder`, as an
/// `.editor` file writes it: where it was asked, then the answer.
fn editor_answer(server: &Server, folder: &Path, question: &Question) -> String {
    let method = match &question.asked {
        Asked::Hover => "textDocument/hover",
        Asked::Definition => "textDocument/definition",
        Asked::Completion => "textDocument/completion",
        Asked::References => "textDocument/references",
        Asked::Highlight => "textDocument/documentHighlight",
        Asked::Rename(_) => "textDocument/rename",
        Asked::Tokens => "textDocument/semanticTokens/full",
    };
    let uri = Url::from_file_path(folder.join("src").join(&question.file)).unwrap();
    let mut place = json!({
        "textDocument": { "uri": uri },
        "position": { "line": question.line - 1, "character": question.column },
    });
    match &question.asked {
        Asked::Rename(new_name) => place["newName"] = json!(new_name),
        Asked::References => place["context"] = json!({ "includeDeclaration": true }),
        _ => {}
    }
    let request = Request::new(RequestId::from(1), method.to_string(), place);
    let Response { result, error, .. } = server.answer_request(request);
    let result = match (error, &question.asked) {
        (Some(refused), Asked::Rename(_)) => json!(format!("refused: {}", refused.message)),
        (error, _) => {
            assert!(error.is_none(), "{method}: {error:?}");
            result.unwrap_or_default()
        }
    };
    let answer = match &question.asked {
        _ if result.is_null() => "nothing\n".to_string(),
        Asked::Hover => {
            let text = result["contents"]["value"]
                .as_str()
                .expect("a hover is text");
            format!("{}\n", text.trim_end())
        }
        Asked::Definition => {
            let path = Url::parse(result["uri"].as_str().expect("a definition is a place"));
            let path = project::path_text(&path.unwrap().to_file_path().unwrap());
            let start = &result["range"]["start"];
            let line = start["line"].as_u64().unwrap() + 1;
            let column = start["character"].as_u64().unwrap() + 1;
            format!("{path}:{line}:{column}\n")
        }
        Asked::Completion => {
            let items: Vec<CompletionItem> = serde_json::from_value(result).unwrap();
            (items.into_iter())
                .map(|item| {
                    let kind = item.kind.expect("each name has a kind");
                    let detail = item.detail.unwrap_or_default();
                    let line = format!("{} {kind:?} {detail}", item.label);
                    format!("{}\n", line.trim_end())
                })
                .collect()
        }
        // Each place: the file for references, then its line and column.
        Asked::References | Asked::Highlight => {
            let places = result.as_array().expect("places are a list");
            (places.iter())
                .map(|place| {
                    let start = &place["range"]["start"];
                    let line = start["line"].as_u64().unwrap() + 1;
                    let column = start["character"].as_u64().unwrap() + 1;
                    match place["uri"].as_str() {
                        Some(uri) => {
                            let path = Url::parse(uri).unwrap().to_file_path().unwrap();
                            format!("{}:{line}:{column}\n", project::path_text(&path))
                        }
                        None => format!("{line}:{column}\n"),
                    }
                })
                .collect()
        }
        // Each token of the line: its column, length and type.
        Asked::Tokens => {
            let tokens: lsp_types::SemanticTokens = serde_json::from_value(result).unwrap();
            let mut place = (0, 0);
            let mut on_line = String::new();
            for token in tokens.data {
                place = match token.delta_line {
                    0 => (place.0, place.1 + token.delta_start),
                    down => (place.0 + down, token.delta_start),
                };
                if place.0 + 1 != question.line as u32 {
                    continue;
                }
                let token_type = &TOKEN_TYPES[token.token_type as usize];
                let readonly = if token.token_modifiers_bitset == 1 {
                    " readonly"
                } else {
                    ""
                };
                let (column, length) = (place.1 + 1, token.length);
                writeln!(
                    on_line,
                    "{column}+{length} {}{readonly}",
                    token_type.as_str()
                )
                .unwrap();
            }
            on_line
        }
        Asked::Rename(_) if result.is_string() => format!("{}\n", result.as_str().unwrap()),
        // Each edited place, by file, then line and column.
        Asked::Rename(_) => {
            let edit: lsp_types::WorkspaceEdit = serde_json::from_value(result).unwrap();
            let Some(lsp_types::DocumentChanges::Edits(documents)) = edit.document_changes else {
                panic!("a rename is edits of documents");
            };
            let mut places: Vec<(String, u32, u32)> = (documents.into_iter())
                .flat_map(|document| {
                    let uri = document.text_document.uri;
                    let path = project::path_text(&uri.to_file_path().unwrap());
                    (document.edits.into_iter()).map(move |edit| {
                        let lsp_types::OneOf::Left(edit) = edit else {
                            panic!("a rename edit is plain");
                        };
                        let start = edit.range.start;
                        (path.clone(), start.line + 1, start.character + 1)
                    })
                })
                .collect();
            places.sort();
            (places.into_iter())
                .map(|(path, line, column)| format!("{path}:{line}:{column}\n"))
                .collect()
        }
    };
    let asked = match &question.asked {
        Asked::Rename(new_name) => format!("rename {new_name}"),
        asked => asked.word().to_string(),
    };
    let column = question.column + 1;
    format!(
        "== {}:{}:{column} {asked}\n{answer}",
        question.file, question.line
    )
}

#[test]
fn completes_callable_snippets_for_capable_clients() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-snippets-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("main.peep");
    let text = "\
struct Point { x: i32 }
fn Point::more(&self, amount: i32) -> i32 { return self.x + amount; }
fn Zero() -> i32 { return 0; }
fn Add(left: i32, right: i32) -> i32 { return left + right; }
fn Make<T>() -> T { return 0; }
fn Keep<T>(value: T) -> T { return value; }
fn Special(const N: usize, _: i32, rest: ...i32) -> i32 { return 0; }
iface Scale { fn step(&self, factor: i32) -> i32 }
fn main(scale: &Scale) {
    let p = Point::{ x = 0 };
    let a = Ze;
    let b = Ad;
    let c = p.mo;
    let d = Point::mo;
    let e = 1 |> Ad;
    let f = Add(1, 2);
    let g: Point = p;
    let h = \"😀\"; let i = AddTail;
    let j = scale.st;
    let k = p.;
    let l = Point::;
    let m = ;
    let n = Spec;
    let o = Keep::<i32>(1);
    let commented = Ad /// keep both arguments
        (1, 2);
    let generic = Ma;
    let inferred = Ke;
    let piped = 1 |> p.mo;
    let nested = 1 |> Add(Ad);
    let owner = Box::Ta;
}
struct Box<T> { value: T }
fn Box<T>::Tag() -> i32 { return 9; }
fn after() { let done = Keep::<i32>(1); }
";
    std::fs::write(&file, text).unwrap();
    let uri = Url::from_file_path(&file).unwrap();
    let add_snippet = "Add(${1:left}, ${2:right})$0";
    // Each edit's columns are UTF-16, including the word after the emoji.
    let cases = [
        ("Ze;̲", "Zero", Some(("Zero()$0", 12, 14)), None),
        ("b = Ad;̲", "Add", Some((add_snippet, 12, 14)), None),
        ("p.mo;̲", "more", Some(("more(${1:amount})$0", 14, 16)), None),
        (
            "Point::mo;̲",
            "more",
            Some(("more(${1:self}, ${2:amount})$0", 19, 21)),
            None,
        ),
        ("|> Ad;̲", "Add", Some(("Add(${1:right})$0", 17, 19)), None),
        ("Add(̲1, 2)", "Add", None, None),
        ("Point ̲= p", "Point", None, None),
        ("Point ̲= p", "Add", None, None),
        ("b = Ad;̲", "p", None, None),
        (
            "scale.st;̲",
            "step",
            Some(("step(${1:factor})$0", 18, 20)),
            None,
        ),
        (
            "k = p.;̲",
            "more",
            Some(("more(${1:amount})$0", 14, 14)),
            None,
        ),
        (
            "l = Point::;̲",
            "more",
            Some(("more(${1:self}, ${2:amount})$0", 19, 19)),
            None,
        ),
        ("m = ;̲", "Add", Some((add_snippet, 12, 12)), None),
        (
            "Spec;̲",
            "Special",
            Some(("Special(${1:N}, ${2:argument})$0", 12, 16)),
            None,
        ),
        ("Keep:̲:<i32>", "Keep", None, None),
        ("Ad ̲/// keep", "Add", None, None),
        ("Ma;̲", "Make", Some(("Make::<${1:T}>()$0", 18, 20)), None),
        (
            "Box::Ta;̲",
            "Tag",
            Some(("::<${1:T}>::Tag()$0", 19, 23)),
            None,
        ),
        ("Ke;̲", "Keep", Some(("Keep(${1:value})$0", 19, 21)), None),
        ("|> p.mo;̲", "more", Some(("more()$0", 23, 25)), None),
        ("(Ad)̲;", "Add", Some((add_snippet, 26, 28)), None),
        (
            "AddT̲ail;",
            "Add",
            Some((add_snippet, 26, 33)),
            Some((26, 33)),
        ),
        (
            "A̲ddTail;",
            "Add",
            Some((add_snippet, 26, 33)),
            Some((26, 33)),
        ),
    ];

    for snippet_support in [true, false] {
        let (server, client) = Connection::memory();
        let thread = std::thread::spawn(move || {
            serve_connection(server, Path::new("no-libraries"), Machine::host().unwrap()).unwrap();
        });
        let request = |method: &str, params| {
            let id = RequestId::from(1);
            let message = Request::new(id.clone(), method.to_string(), params);
            client.sender.send(message.into()).unwrap();
            loop {
                match client
                    .receiver
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                {
                    Message::Response(response) => {
                        assert_eq!(response.id, id);
                        assert!(response.error.is_none(), "{response:?}");
                        return response.result.unwrap();
                    }
                    Message::Notification(note)
                        if note.method == "textDocument/publishDiagnostics" => {}
                    other => panic!("unexpected message for {method}: {other:?}"),
                }
            }
        };
        let notify = |method: &str, params| {
            let message = Notification::new(method.to_string(), params);
            client.sender.send(message.into()).unwrap();
        };
        let capabilities = if snippet_support {
            json!({ "textDocument": { "completion": { "completionItem": { "snippetSupport": true } } } })
        } else {
            json!({})
        };
        request("initialize", json!({ "capabilities": capabilities }));
        notify("initialized", json!({}));
        notify(
            "textDocument/didOpen",
            json!({ "textDocument": { "uri": uri, "languageId": "peeper", "version": 1, "text": text } }),
        );

        for (needle, label, snippet, plain_range) in cases {
            let params = place(&uri, text, needle, 0);
            let line = params["position"]["line"].as_u64().unwrap();
            let result = request("textDocument/completion", params);
            let (index, item) = result
                .as_array()
                .unwrap_or_else(|| panic!("no completions at {needle}: {result}"))
                .iter()
                .enumerate()
                .find(|(_, item)| item["label"] == label)
                .unwrap_or_else(|| panic!("no {label} at {needle}: {result}"));
            let context = format!("{needle}, {label}, snippetSupport={snippet_support}");
            assert_eq!(item["sortText"], format!("{index:05}"), "{context}");
            if label == "Add" {
                assert_eq!(item["kind"], 3, "{context}");
                assert_eq!(
                    item["detail"], "fn Add(left: i32, right: i32) -> i32",
                    "{context}"
                );
            }

            let snippet = snippet.filter(|_| snippet_support);
            let format = snippet.map(|_| json!(2));
            assert_eq!(item.get("insertTextFormat"), format.as_ref(), "{context}");
            let filter = (snippet_support && label == "Tag").then(|| json!("::Tag"));
            assert_eq!(item.get("filterText"), filter.as_ref(), "{context}");
            let expected = snippet.or_else(|| plain_range.map(|(start, end)| (label, start, end)));
            let edit = expected.map(|(new_text, start, end)| {
                json!({
                    "range": {
                        "start": { "line": line, "character": start },
                        "end": { "line": line, "character": end },
                    },
                    "newText": new_text,
                })
            });
            assert_eq!(item.get("textEdit"), edit.as_ref(), "{context}");
        }

        request("shutdown", serde_json::Value::Null);
        notify("exit", serde_json::Value::Null);
        thread.join().unwrap();
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn kept_facts_require_current_project_text() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-snapshot-{}", std::process::id()));
    let src = folder.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        folder.join("peeper.toml"),
        "name = \"app\"\nbuild = \"program\"\n",
    )
    .unwrap();
    let main = src.join("main.peep");
    let util = src.join("util.peep");
    let main_uri = Url::from_file_path(&main).unwrap();
    let util_uri = Url::from_file_path(&util).unwrap();
    let unused = "import \"app:util\";\nfn main() {}\n";
    let used = "import \"app:util\";\nfn main() { let v = util::Value; }\n";
    let original = "const Value: i32 = 1;\n";
    let broken = "import \"app:absent\";\nconst Value: i32 = 1;\n";
    std::fs::write(&main, unused).unwrap();
    std::fs::write(&util, original).unwrap();
    let mut server = started(Path::new("no-libraries"), json!({}));
    for (uri, text) in [(&main_uri, unused), (&util_uri, original)] {
        let params = json!({
            "textDocument": { "uri": uri, "languageId": "peeper", "version": 1, "text": text }
        });
        server.receive(Notification::new("textDocument/didOpen".to_string(), params).into());
    }
    let change = |server: &mut Server, uri: &Url, version: i32, text: &str| {
        let params = json!({
            "textDocument": { "uri": uri, "version": version },
            "contentChanges": [{ "text": text }],
        });
        server.receive(Notification::new("textDocument/didChange".to_string(), params).into());
    };
    let rename = |server: &Server, text: &str| {
        let mut params = place(&util_uri, text, "Value", 0);
        params["newName"] = json!("NewValue");
        server.answer_request(Request::new(
            RequestId::from(1),
            "textDocument/rename".to_string(),
            params,
        ))
    };
    let references = |server: &Server, text: &str| {
        let mut params = place(&util_uri, text, "Value", 0);
        params["context"] = json!({ "includeDeclaration": true });
        let response = server.answer_request(Request::new(
            RequestId::from(1),
            "textDocument/references".to_string(),
            params,
        ));
        assert!(response.error.is_none());
        response.result.unwrap()
    };

    change(&mut server, &main_uri, 2, used);
    let pending = rename(&server, original);
    server.check_pending();
    let renamed = rename(&server, original);
    assert!(renamed.error.is_none(), "{:?}", renamed.error);
    let renamed = renamed.result.unwrap();
    assert_eq!(renamed["changes"].as_object().unwrap().len(), 2);
    assert_eq!(references(&server, original).as_array().unwrap().len(), 2);

    change(&mut server, &main_uri, 3, &format!("\n{used}"));
    change(&mut server, &util_uri, 2, broken);
    server.check_pending();
    let broken_refs = references(&server, broken);
    let broken_rename = rename(&server, broken);
    change(&mut server, &util_uri, 3, original);
    server.check_pending();
    let recovered = references(&server, original);
    assert_eq!(recovered.as_array().unwrap().len(), 2);
    let usage = recovered
        .as_array()
        .unwrap()
        .iter()
        .find(|location| location["uri"] == json!(main_uri))
        .unwrap();
    assert_eq!(usage["range"]["start"]["line"], 2);

    _ = std::fs::remove_dir_all(&folder);
    assert!(broken_refs.as_array().unwrap().is_empty(), "{broken_refs}");
    assert!(broken_rename.error.is_some(), "{broken_rename:?}");
    assert!(pending.error.is_some(), "{pending:?}");
}

#[test]
fn closing_unsaved_standalone_clears_its_diagnostics() {
    let folder = std::env::temp_dir().join(format!("peeper-lsp-close-{}", std::process::id()));
    let file = folder.join("unsaved.peep");
    let uri = Url::from_file_path(&file).unwrap();
    let mut server = started(Path::new("no-libraries"), json!({}));
    let open = json!({
        "textDocument": {
            "uri": uri, "languageId": "peeper", "version": 1,
            "text": "fn main() { let x = Missing; }\n",
        }
    });
    let diagnostics = |messages: Vec<Message>| {
        messages
            .into_iter()
            .filter_map(|message| match message {
                Message::Notification(note) if note.method == "textDocument/publishDiagnostics" => {
                    Some(serde_json::from_value::<PublishDiagnosticsParams>(note.params).unwrap())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let opened = diagnostics(
        server.receive(Notification::new("textDocument/didOpen".to_string(), open).into()),
    );
    assert_eq!(opened.len(), 1);
    assert!(!opened[0].diagnostics.is_empty());
    let close = json!({ "textDocument": { "uri": uri } });
    let closed = diagnostics(
        server.receive(Notification::new("textDocument/didClose".to_string(), close).into()),
    );
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].uri, uri);
    assert!(closed[0].diagnostics.is_empty());
    assert!(server.checked.is_empty());
}

#[test]
fn references_respect_include_declaration() {
    let uri = Url::from_file_path(MAIN_FILE).unwrap();
    let text = "const Value: i32 = 1;\nfn main() { let local = Value; let other = local; }\n";
    let mut server = started(Path::new("no-libraries"), json!({}));
    let open = json!({
        "textDocument": { "uri": uri, "languageId": "peeper", "version": 1, "text": text }
    });
    server.receive(Notification::new("textDocument/didOpen".to_string(), open).into());
    for name in ["Value", "local"] {
        for (include_declaration, expected) in [(false, 1), (true, 2)] {
            let mut params = place(&uri, text, name, 1);
            params["context"] = json!({ "includeDeclaration": include_declaration });
            let response = server.answer_request(Request::new(
                RequestId::from(1),
                "textDocument/references".to_string(),
                params,
            ));
            assert!(response.error.is_none());
            let places = response.result.unwrap();
            assert_eq!(
                places.as_array().unwrap().len(),
                expected,
                "{name}: {places}"
            );
            assert_eq!(
                places[expected - 1]["range"]["start"],
                place(&uri, text, name, 1)["position"]
            );
        }
    }
}

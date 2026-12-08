//! The checker a web page runs, built for `wasm32-wasip1`: reads a request from
//! stdin as a JSON object, with `files`, an object from file path to text, and
//! `run`, true to run the program as well, or `place`, a place in one file to
//! answer hover and go to definition at, or what `place.ask` names there
//! (`Ask`), or `tokens`, a file to color each name of. It writes the
//! program's diagnostics to stdout as a JSON list, for a run an object
//! (`run`), for a place an object (`at_place`), and for tokens an object
//! (`tokens`). The files are a
//! project, as on a disk: peeper.toml and src/main.peep at the least, and a file
//! imports another by the name in peeper.toml, as "name:path", so a message names
//! a file as the page does. Nothing is read from a disk. The compiler can
//! overflow wasm's stack on very deep code, so a page runs a new instance for each
//! check, and one crash loses nothing.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

use diagnostics::Diagnostic;
use diagnostics::Label;
use diagnostics::Severity;
use diagnostics::printer;
use eval::interpreter::program::Stream;
use eval::interpreter::program::Written;
use machine::Machine;
use project::manifest;
use serde_json::Value;
use serde_json::json;
use source::SourceFile;

/// Every file of the bundled libraries, by its path in `_builtin_library`
/// (`core/src/global.peep`), since there is no disk to find them on;
/// build.rs lists them.
const LIBRARY_FILES: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/library_files.rs"));

/// Where the bundled libraries' files seem to be, beside the page's files.
const LIBRARY_ROOT: &str = "/";

/// The target a check assumes: what most programs are built for.
const TARGET: &str = "x86_64-linux";

fn main() -> ExitCode {
    let mut input = String::new();
    if let Err(error) = std::io::stdin().read_to_string(&mut input) {
        eprintln!("cannot read the files: {error}");
        return ExitCode::FAILURE;
    }
    let request = serde_json::from_str::<Value>(&input).and_then(|mut request| {
        let files = request.get_mut("files").map(Value::take);
        let files = serde_json::from_value(files.unwrap_or_default())?;
        Ok((files, request))
    });
    let (files, request) = match request {
        Ok(read) => read,
        Err(error) => {
            eprintln!("the request is not an object with `files` of texts: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(file) = request["tokens"].as_str() {
        println!("{}", tokens(files, file));
        return ExitCode::SUCCESS;
    }
    let Some(place) = request.get("place") else {
        let answer = if request["run"] == true {
            run(files)
        } else {
            check(files)
        };
        println!("{answer}");
        return ExitCode::SUCCESS;
    };
    let ask = match (place["ask"].as_str(), place["new_name"].as_str()) {
        (None, _) => Ask::HoverAndDefinition,
        (Some("completion"), _) => Ask::Completion,
        (Some("references"), _) => Ask::References,
        (Some("rename"), Some(new_name)) => Ask::Rename(new_name),
        _ => {
            eprintln!(
                "the request's `place.ask` is not `completion`, `references`, or `rename` with a `new_name`"
            );
            return ExitCode::FAILURE;
        }
    };
    let position =
        (place["file"].as_str()).zip(place["line"].as_u64().zip(place["column"].as_u64()));
    let Some((file, (line, column))) = position else {
        eprintln!("the request's `place` is not an object with a `file`, `line` and `column`");
        return ExitCode::FAILURE;
    };
    println!(
        "{}",
        at_place(files, (file, line as usize, column as usize), ask)
    );
    ExitCode::SUCCESS
}

/// The project `files` make up: `files` maps each file's path in the project
/// to its text. The error is why peeper.toml gives no project, as a full
/// message.
fn project_of(files: &HashMap<String, String>) -> Result<project::Project, String> {
    let Some(text) = files.get(manifest::FILE_NAME) else {
        return Err(format!("no {} in this project", manifest::FILE_NAME));
    };
    let manifest = manifest::parse(text, Path::new(manifest::FILE_NAME))?;
    // Each top folder of the libraries is a library, as on a disk.
    let mut folders: Vec<&str> = (LIBRARY_FILES.iter())
        .filter_map(|&(path, _)| path.split_once('/').map(|(folder, _)| folder))
        .collect();
    folders.sort();
    folders.dedup();
    let libraries = project::library_packages(folders.into_iter().map(|name| {
        let folder = Path::new(LIBRARY_ROOT).join(name);
        let file = format!("{name}/{}", manifest::FILE_NAME);
        let manifest = match LIBRARY_FILES.iter().find(|&&(path, _)| path == file) {
            Some(&(_, text)) => manifest::parse(text, &folder.join(manifest::FILE_NAME)),
            None => Err(manifest::not_found(&folder)),
        };
        (folder, manifest)
    }))?;
    project::project_in(PathBuf::new(), manifest, libraries)
}

/// The program of `project`, whose files are `files` and the bundled
/// libraries'.
fn load(project: &project::Project, files: HashMap<String, String>) -> model::program::Program {
    let page_files = files
        .into_iter()
        .map(|(name, text)| (PathBuf::from(name), text));
    let library_files = (LIBRARY_FILES.iter())
        .map(|&(path, text)| (Path::new(LIBRARY_ROOT).join(path), text.to_string()));
    let open_files: HashMap<PathBuf, String> = page_files.chain(library_files).collect();
    project::load(project, &open_files, project::Load::Fresh)
}

/// The diagnostics of the program `files` make up, as `peeper check` finds
/// them (`diagnostics_json`). `files` maps each file's path in the project to its text.
fn check(files: HashMap<String, String>) -> Value {
    let program = match project_of(&files) {
        Ok(project) => load(&project, files),
        // It has no code, as the command line's has none, and its place is
        // the file's start: `manifest` reports no position.
        Err(message) => {
            let start = json!({ "line": 1, "column": 1 });
            return json!([{
                "severity": "error",
                "code": "",
                "message": message,
                "place": {
                    "file": manifest::FILE_NAME,
                    "start": start,
                    "end": start,
                    "message": "",
                },
                "related": [],
            }]);
        }
    };
    let target = Machine::named(TARGET).expect("the target is a machine");
    let results = compile::run(
        &program,
        target,
        compile::Results::default(),
        false,
        &mut |_| {},
    );
    diagnostics_json(&program, &results)
}

/// Compiles the program `files` make up and runs it with no backend. Gives its
/// `diagnostics` as a terminal shows them, in its colors, and `run`, null
/// unless they let it start, with its `output` in the order it wrote it (a
/// panic's text last), each piece a `text` and its `stream`, and its
/// `exit_code`.
fn run(files: HashMap<String, String>) -> Value {
    let project = match project_of(&files) {
        Ok(project) => project,
        Err(message) => return json!({ "diagnostics": message, "run": null }),
    };
    if project.entry.is_none() {
        let message = manifest::library_has_no_main(&project.name);
        return json!({ "diagnostics": message, "run": null });
    }
    let program = load(&project, files);
    let target = Machine::named(TARGET).expect("the target is a machine");
    let (results, ran) = compile::interpret(&program, target);
    let ran = ran.map(|ran| {
        let piece = |written: &Written| {
            let stream = match written.stream {
                Stream::Stdout => "stdout",
                Stream::Stderr => "stderr",
            };
            json!({ "stream": stream, "text": String::from_utf8_lossy(&written.text) })
        };
        let output: Vec<Value> = ran.output.iter().map(piece).collect();
        json!({ "output": output, "exit_code": ran.exit_code })
    });
    let found: Vec<Diagnostic> = compile::reported(&program, &results);
    let mut printed = Vec::new();
    printer::print(
        &mut printed,
        &found,
        &program.source_map(),
        Some(&lexer::highlights),
    )
    .expect("writing to memory cannot fail");
    json!({ "diagnostics": String::from_utf8_lossy(&printed), "run": ran })
}

/// What a `place` request asks there.
enum Ask<'r> {
    /// What hover shows, and where the name there is declared.
    HoverAndDefinition,
    Completion,
    /// Every place the name there is written, which highlight takes too.
    References,
    /// The places to write the name there as the new name given.
    Rename(&'r str),
}

/// The answer to `ask` at the 1-based `line` and UTF-16 `column` of `file`,
/// one of `files`, in the program they make up. Hover is Markdown
/// (`editor::hover`), and definition where the name there is declared
/// (`editor::definition`), each null when nothing is there; a declaration
/// in a bundled library, which the page does not have, is too. Completion
/// gives names, snippets and their edit range. References give each place
/// the name is written in the page's files, from a compile that keeps its
/// facts (`editor::references`), and rename the places to edit, or why it
/// is `refused` (`editor::rename`). A place is a `file` with its `start`
/// and `end`.
fn at_place(
    files: HashMap<String, String>,
    (file, line, column): (&str, usize, usize),
    ask: Ask,
) -> Value {
    let Ok(project) = project_of(&files) else {
        // `check` reports why.
        return match ask {
            Ask::HoverAndDefinition => json!({ "hover": null, "definition": null }),
            Ask::Completion => json!({ "completion": null }),
            Ask::References => json!({ "references": [] }),
            Ask::Rename(_) => json!({ "refused": "the files are not a project" }),
        };
    };
    let page_files: Vec<String> = files.keys().cloned().collect();
    let program = load(&project, files);
    let target = Machine::named(TARGET).expect("the target is a machine");
    let (programs, file) = ([&program], Path::new(file));
    let kept = || {
        compile::run(
            &program,
            target,
            compile::Results::reusable(),
            false,
            &mut |_| {},
        )
    };
    match ask {
        Ask::HoverAndDefinition => {
            let hover = editor::hover(&programs, file, line, column, target);
            let definition = editor::definition(&programs, file, line, column, target)
                .filter(|(file, _)| page_files.contains(&file.path))
                .map(|(file, declared)| place_json(file, declared));
            json!({ "hover": hover, "definition": definition })
        }
        Ask::Completion => {
            let found = editor::completion(&programs, file, line, column, target, true)
                .map(completion_json);
            json!({ "completion": found })
        }
        Ask::References => {
            let results = kept();
            let places = editor::references(&program, &results, file, line, column);
            let places = (places.into_iter())
                .filter(|(file, _)| page_files.contains(&file.path))
                .map(|(file, span)| place_json(file, span));
            json!({ "references": places.collect::<Vec<_>>() })
        }
        Ask::Rename(new_name) => {
            let results = kept();
            match editor::rename(
                &program,
                &results,
                &project.name,
                (file, line, column),
                new_name,
            ) {
                Ok(places) => {
                    let places = places
                        .into_iter()
                        .map(|(file, span)| place_json(file, span));
                    json!({ "rename": places.collect::<Vec<_>>() })
                }
                Err(refused) => json!({ "refused": refused }),
            }
        }
    }
}

/// Each name written in `file`, one of `files`, from its `start` to its
/// `end`, with its `type`, a token type of the language server protocol,
/// and whether it is `readonly`, a constant (`editor::name_classes`), from
/// a compile that keeps its facts. None when the files make no project.
fn tokens(files: HashMap<String, String>, file: &str) -> Value {
    let Ok(project) = project_of(&files) else {
        return json!({ "tokens": [] }); // `check` reports why
    };
    let program = load(&project, files);
    let target = Machine::named(TARGET).expect("the target is a machine");
    let results = compile::run(
        &program,
        target,
        compile::Results::reusable(),
        false,
        &mut |_| {},
    );
    let Some(module) = program.module_of(Path::new(file)) else {
        return json!({ "tokens": [] });
    };
    let written = &module.ast.file;
    let classes = editor::name_classes(&program, &results, Path::new(file));
    let tokens = classes.into_iter().map(|(span, class)| {
        let (token_type, readonly) = match class {
            editor::NameClass::Module => ("namespace", false),
            editor::NameClass::Type => ("type", false),
            editor::NameClass::Struct => ("struct", false),
            editor::NameClass::Interface => ("interface", false),
            editor::NameClass::Enum => ("enum", false),
            editor::NameClass::TypeParameter => ("typeParameter", false),
            editor::NameClass::Function => ("function", false),
            editor::NameClass::Method => ("method", false),
            editor::NameClass::Field => ("property", false),
            editor::NameClass::Parameter => ("parameter", false),
            editor::NameClass::Variable => ("variable", false),
            editor::NameClass::Constant => ("variable", true),
        };
        json!({
            "start": position(written, span.start),
            "end": position(written, span.end),
            "type": token_type,
            "readonly": readonly,
        })
    });
    json!({ "tokens": tokens.collect::<Vec<_>>() })
}

/// The place `span` of `file`: its `file`, `start` and `end`.
fn place_json(file: &SourceFile, span: source::Span) -> Value {
    json!({
        "file": file.path,
        "start": position(file, span.start),
        "end": position(file, span.end),
    })
}

/// Monaco's kind names and one UTF-16 replacement range for the whole list.
fn completion_json(found: editor::Completions<'_>) -> Value {
    let items: Vec<_> = found
        .items
        .into_iter()
        .map(|item| {
            let kind = match item.kind {
                editor::NameKind::Function => "Function",
                editor::NameKind::Method => "Method",
                editor::NameKind::Field => "Field",
                editor::NameKind::Variable => "Variable",
                editor::NameKind::Constant => "Constant",
                editor::NameKind::Type => "Struct",
                editor::NameKind::Interface => "Interface",
                editor::NameKind::Enum => "Enum",
                editor::NameKind::Module => "Module",
                editor::NameKind::TypeParameter => "TypeParameter",
            };
            let snippet = item.snippet.as_ref();
            let mut answer = json!({
                "name": item.name, "kind": kind, "detail": item.declared,
                "snippet": snippet.map(|snippet| &snippet.text),
            });
            if let Some((start, filter)) = snippet.and_then(|snippet| snippet.prefix.as_ref()) {
                answer["startColumn"] = json!(found.file.utf16_position(*start as usize).1);
                answer["filterText"] = json!(filter);
            }
            answer
        })
        .collect();
    json!({
        "start": position(found.file, found.word.start),
        "end": position(found.file, found.word.end),
        "items": items,
    })
}

/// Each diagnostic of `program` and `results`: its `severity`, `code` and full
/// `message`, its primary `place` (null when it has none) and the `related`
/// places; a place has its `file`, its `start` and `end`, and its own
/// `message`.
fn diagnostics_json(program: &model::program::Program, results: &compile::Results) -> Value {
    let map = program.source_map();
    let place = |label: &Label| {
        let (file, span) = map.locate(&label.at);
        json!({
            "file": file.path,
            "start": position(file, span.start),
            "end": position(file, span.end),
            "message": label.message,
        })
    };
    let entries = compile::reported(program, results)
        .into_iter()
        .map(|diagnostic| {
            let severity = match diagnostic.code.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
                Severity::Info => "info",
                Severity::Hint => "hint",
            };
            let mut places = diagnostic.labels.iter().map(place);
            json!({
                "severity": severity,
                "code": diagnostic.code.id,
                "message": diagnostic.full_message(),
                "place": places.next(),
                "related": places.collect::<Vec<_>>(),
            })
        });
    Value::Array(entries.collect())
}

/// The 1-based line and UTF-16 column of `offset` in `file`.
fn position(file: &SourceFile, offset: u32) -> Value {
    let (line, column) = file.utf16_position(offset as usize);
    json!({ "line": line, "column": column })
}

#[cfg(test)]
mod tests;

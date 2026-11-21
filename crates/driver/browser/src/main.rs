//! The checker a web page runs, built for `wasm32-wasip1`: reads a request from
//! stdin as a JSON object, with `files`, an object from file path to text, and
//! `run`, true to run the program as well, or `place`, a place in one file to
//! answer hover and go to definition at. It writes the program's diagnostics
//! to stdout as a JSON list, for a run an object (`run`), and for a place an
//! object (`at_place`). The files are a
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
use model::machine::Machine;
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
    let Some(place) = request.get("place") else {
        let answer = if request["run"] == true {
            run(files)
        } else {
            check(files)
        };
        println!("{answer}");
        return ExitCode::SUCCESS;
    };
    let place = (place["file"].as_str()).zip(place["line"].as_u64().zip(place["column"].as_u64()));
    let Some((file, (line, column))) = place else {
        eprintln!("the request's `place` is not an object with a `file`, `line` and `column`");
        return ExitCode::FAILURE;
    };
    println!("{}", at_place(files, file, line as usize, column as usize));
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
    project::load(project, &open_files)
}

/// The diagnostics of the program `files` make up, as `peeper check` finds
/// them (`diagnostics_json`). `files` maps each file's path in the project to its text.
fn check(files: HashMap<String, String>) -> Value {
    let program = match project_of(&files) {
        Ok(project) => load(&project, files),
        Err(message) => return json!([manifest_entry(&message)]),
    };
    let target = Machine::named(TARGET).expect("the target is a machine");
    let results = compile::run(
        &program,
        target,
        compile::Results::default(),
        compile::Options::default(),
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
    let found: Vec<Diagnostic> = all_diagnostics(&program, &results).cloned().collect();
    let mut printed = Vec::new();
    printer::print(&mut printed, &found, Some(&lexer::highlights))
        .expect("writing to memory cannot fail");
    json!({ "diagnostics": String::from_utf8_lossy(&printed), "run": ran })
}

/// What hover shows at the 1-based `line` and UTF-16 `column` of `file`, one
/// of `files`, in the program they make up (`editor::hover`), as Markdown,
/// and where the name there is declared (`editor::definition`): its `file`
/// with its `start` and `end`. Each is null when nothing is there, and a
/// declaration in a bundled library, which the page does not have, is too.
fn at_place(files: HashMap<String, String>, file: &str, line: usize, column: usize) -> Value {
    let nothing = json!({ "hover": null, "definition": null });
    let Ok(project) = project_of(&files) else {
        return nothing; // `check` reports why
    };
    let page_files: Vec<String> = files.keys().cloned().collect();
    let program = load(&project, files);
    let target = Machine::named(TARGET).expect("the target is a machine");
    let mut found = editor::Found::default();
    compile::run(
        &program,
        target,
        compile::Results::default(),
        compile::Options {
            record_facts: true,
            ..compile::Options::default()
        },
        &mut |output| {
            let (file, facts) = editor::facts::output_facts(&program, output);
            found.facts.entry(file).or_default().extend(facts);
        },
    );
    found.program = Some(program);
    let program = found.program.as_ref().expect("the program was just kept");
    let Some(module) = program.module_of(Path::new(file)) else {
        return nothing;
    };
    let modules = [(&found, module)];
    let hover = editor::hover(&modules, line, column, target.pointer_bits);
    let definition = editor::definition(&modules, line, column)
        .filter(|(file, _)| page_files.contains(&file.path))
        .map(|(file, declared)| {
            json!({
                "file": file.path,
                "start": position(file, declared.start),
                "end": position(file, declared.end),
            })
        });
    json!({ "hover": hover, "definition": definition })
}

/// Every diagnostic of `program` and `results`, the loader's first.
fn all_diagnostics<'a>(
    program: &'a model::program::Program,
    results: &'a compile::Results,
) -> impl Iterator<Item = &'a Diagnostic> {
    program.diagnostics.iter().chain(results.diagnostics())
}

/// Each diagnostic of `program` and `results`: its `severity`, `code` and full
/// `message`, its primary `place` (null when it has none) and the `related`
/// places; a place has its `file`, its `start` and `end`, and its own
/// `message`.
fn diagnostics_json(program: &model::program::Program, results: &compile::Results) -> Value {
    let place = |label: &Label| {
        json!({
            "file": label.file.path,
            "start": position(&label.file, label.span.start),
            "end": position(&label.file, label.span.end),
            "message": label.message,
        })
    };
    let entries = all_diagnostics(program, results).map(|diagnostic| {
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

/// `message`, why peeper.toml gives no project, as an entry of `diagnostics_json`. It
/// has no code, as the command line's has none, and its place is the file's
/// start: `manifest` reports no position.
fn manifest_entry(message: &str) -> Value {
    let start = json!({ "line": 1, "column": 1 });
    json!({
        "severity": "error",
        "code": "",
        "message": message,
        "place": { "file": manifest::FILE_NAME, "start": start, "end": start, "message": "" },
        "related": [],
    })
}

/// The 1-based line and UTF-16 column of `offset` in `file`.
fn position(file: &SourceFile, offset: u32) -> Value {
    let (line, column) = file.utf16_position(offset as usize);
    json!({ "line": line, "column": column })
}

#[cfg(test)]
mod tests;

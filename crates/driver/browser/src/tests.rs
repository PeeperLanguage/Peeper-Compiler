use super::*;
use eval::interpreter::program::Stream;
use lsp_server::Notification;
use lsp_server::Request;
use lsp_server::RequestId;
use lsp_server::Response;
use lsp_types::Url;
use serde_json::Value;
use test_programs::Mode;
use test_programs::TestProgram;

const MANIFEST: &str = manifest::FILE_NAME;

/// The project named playground of the files `entries`, each a path in `src`
/// and its text.
fn files(entries: &[(&str, &str)]) -> HashMap<String, String> {
    let sources = entries
        .iter()
        .map(|&(name, text)| (format!("src/{name}"), text.to_string()));
    let manifest = (MANIFEST.to_string(), "name = \"playground\"\n".to_string());
    sources.chain([manifest]).collect()
}

/// The page's server's answer to the request `method` with `params`.
fn ask(method: &str, params: Value) -> Response {
    let request = Request::new(RequestId::from(1), method.to_string(), params);
    let sent = SERVER.with_borrow_mut(|server| server.receive(request.into()));
    let response = sent.into_iter().find_map(|message| match message {
        Message::Response(response) => Some(response),
        _ => None,
    });
    response.expect("a request is answered")
}

/// What `peeper/run` gives for the project `files`.
fn run(files: HashMap<String, String>) -> Value {
    let Response { result, error, .. } = ask("peeper/run", json!({ "files": files }));
    assert!(error.is_none(), "{error:?}");
    result.expect("a run has a result")
}

/// The folder the page opens its project at; on Windows, where these tests
/// may run, a path from the root needs a drive.
#[cfg(unix)]
const PAGE_ROOT: &str = "/playground";
#[cfg(windows)]
const PAGE_ROOT: &str = "C:/playground";

/// The URI of `file`, a path in the project the page opens at `PAGE_ROOT`.
fn page_uri(file: &str) -> Url {
    Url::from_file_path(Path::new(PAGE_ROOT).join(file)).expect("an absolute path")
}

/// Opens each of `files` in the page's server, as the page opens them.
fn open(files: &HashMap<String, String>) {
    for (file, text) in files {
        let document =
            json!({ "uri": page_uri(file), "languageId": "peeper", "version": 1, "text": text });
        let open = Notification::new(
            "textDocument/didOpen".to_string(),
            json!({ "textDocument": document }),
        );
        SERVER.with_borrow_mut(|server| server.receive(open.into()));
    }
}

/// The request `method`'s result at the 0-based `line` and UTF-16
/// `character` of src/main.peep, with the other `params` given.
fn at(method: &str, line: u32, character: u32, params: Value) -> Response {
    let mut place = json!({
        "textDocument": { "uri": page_uri("src/main.peep") },
        "position": { "line": line, "character": character },
    });
    place
        .as_object_mut()
        .expect("a place is an object")
        .extend(params.as_object().cloned().unwrap_or_default());
    ask(method, place)
}

/// A place in a page file as LSP gives it, on one 0-based line.
fn location(file: &str, line: u32, start: u32, end: u32) -> Value {
    let range = json!({
        "start": { "line": line, "character": start },
        "end": { "line": line, "character": end },
    });
    json!({ "uri": page_uri(file), "range": range })
}

/// What `files` load to, beside the bundled libraries as a page has them.
fn loaded(files: HashMap<String, String>) -> model::program::Program {
    let (packages, mut texts) = bundled();
    let manifest = manifest::parse(&files[MANIFEST], Path::new(MANIFEST));
    let project = project::project_in(PathBuf::new(), manifest, packages).expect("a project");
    texts.extend(
        files
            .into_iter()
            .map(|(file, text)| (PathBuf::from(file), text)),
    );
    project::load(&project, &texts, project::Load::Fresh)
}

/// The text of a terminal's colored output, with the codes that color it
/// taken out.
fn plain(colored: &Value) -> String {
    let colored = colored.as_str().expect("diagnostics are text");
    let mut parts = colored.split('\u{1b}');
    let first = parts.next().unwrap_or_default().to_string();
    parts.fold(first, |text, part| {
        text + part.split_once('m').map_or(part, |(_, rest)| rest)
    })
}

/// Each module of `core` on disk is built in: a program importing them all
/// finds each one.
#[test]
fn every_core_module_is_built_in() {
    let core = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../_builtin_library/core/src");
    let imports: String = std::fs::read_dir(core)
        .expect("the core library is there")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "peep")
        })
        .map(|path| {
            let module = path
                .file_stem()
                .expect("a file has a name")
                .to_string_lossy();
            format!("import \"core:{module}\";\n")
        })
        .collect();
    assert!(imports.contains("core:memory"), "{imports}");
    let ran = run(files(&[(
        "main.peep",
        &format!("{imports}fn main() {{}}\n"),
    )]));
    let printed = plain(&ran["diagnostics"]);
    assert!(!printed.contains("error"), "{printed}");
    assert_eq!(ran["run"]["exit_code"], 0);
}

#[test]
fn a_syntax_error_the_parser_read_past_does_not_start() {
    let text = "fn main() {\n    println(1)\n}\n";
    let found = run(files(&[("main.peep", text)]));
    assert!(plain(&found["diagnostics"]).contains("[P0002]"));
    assert_eq!(found["run"], Value::Null);
}

#[test]
fn a_run_gives_what_a_program_printed_or_why_it_did_not_start() {
    let ran = run(files(&[(
        "main.peep",
        "fn main() -> i32 {\n    println(40 + 2);\n    return 3;\n}\n",
    )]));
    assert_eq!(ran["diagnostics"], "");
    assert_eq!(
        ran["run"],
        json!({ "output": [{ "stream": "stdout", "text": "42\n" }], "exit_code": 3 })
    );

    let broken = run(files(&[("main.peep", "fn main() {\n    missing();\n}\n")]));
    assert_eq!(broken["run"], Value::Null);
    assert!(plain(&broken["diagnostics"]).contains("missing"));

    // No `main`, and then no entry file at all.
    let no_main = run(files(&[("main.peep", "fn other() {}\n")]));
    assert_eq!(no_main["run"], Value::Null);
    assert!(plain(&no_main["diagnostics"]).contains("[M0006]"));
    let no_file = run(files(&[("other.peep", "fn other() {}\n")]));
    assert_eq!(no_file["run"], Value::Null);
    assert!(plain(&no_file["diagnostics"]).contains("Compilation failed"));

    // A panic is a run that ended, not a diagnostic.
    let panicked = run(files(&[(
        "main.peep",
        "fn main() {\n    panic \"stop\";\n}\n",
    )]));
    assert_eq!(panicked["diagnostics"], "");
    assert_eq!(panicked["run"]["exit_code"], 101);
    assert_eq!(
        panicked["run"]["output"],
        json!([{ "stream": "stderr", "text": "panic: stop\n  - at src/main.peep:2:5\n" }])
    );
}

#[test]
fn the_project_is_named_by_its_manifest() {
    let main = "import \"myapp:math/double\";\nfn main() {\n    println(double::Of(4));\n}\n";
    let mut project = HashMap::from([
        (MANIFEST.to_string(), "name = \"myapp\"\n".to_string()),
        ("src/main.peep".to_string(), main.to_string()),
        (
            "src/math/double.peep".to_string(),
            "fn Of(x: i32) -> i32 {\n    return x * 2;\n}\n".to_string(),
        ),
    ]);
    assert_eq!(run(project.clone())["run"]["output"][0]["text"], "8\n");

    project.insert(MANIFEST.to_string(), "name = \"other\"\n".to_string());
    let printed = plain(&run(project)["diagnostics"]);
    assert!(printed.contains("[M0003]"), "the old name is unknown now");
}

#[test]
fn a_file_outside_src_cannot_be_imported() {
    let mut project = files(&[("main.peep", "import \"playground:notes\";\nfn main() {}\n")]);
    project.insert("notes.peep".to_string(), "fn Of() {}\n".to_string());
    assert!(plain(&run(project)["diagnostics"]).contains("[M0001]"));
}

#[test]
fn a_manifest_that_gives_no_project_does_not_run() {
    let cases = [
        (
            "name = \"my-app\"",
            "peeper.toml: name must start with a letter",
        ),
        ("name =", "peeper.toml: "),
        ("", "peeper.toml: name must start with a letter"),
        (
            "name = \"core\"",
            "peeper.toml: project name `core` is taken",
        ),
    ];
    let gives = |project: HashMap<String, String>, wanted: &str| {
        let ran = run(project);
        let message = plain(&ran["diagnostics"]);
        let said = message
            .strip_prefix("[M0007]: ")
            .expect("the project file's code");
        assert!(said.starts_with(wanted), "{message}");
        assert_eq!(ran["run"], Value::Null);
    };
    for (text, wanted) in cases {
        let mut project = files(&[("main.peep", "fn main() {}\n")]);
        project.insert(MANIFEST.to_string(), text.to_string());
        gives(project, wanted);
    }
    let mut project = files(&[("main.peep", "fn main() {}\n")]);
    project.remove(MANIFEST);
    gives(project, "no peeper.toml in this project");
}

/// Hover and go to definition on the page's server: a call's copy shows
/// the type it gives, a keyword its doc, and a name is declared in a page
/// file or in a bundled library, which the page holds no tab for. A
/// built-in name is declared nowhere.
#[test]
fn a_place_answers_hover_and_definition() {
    let main = "import \"playground:other\";\nimport \"core:memory\";\n\
        fn Positive<T>(const n: T) -> bool {\n    return n > 0;\n}\n\
        fn main() {\n    println(Positive(5), other::Value());\n    let mut x = 1;\n    \
        memory::Replace(i32, &mut x, 2);\n}\n";
    let other = "fn Value() -> i32 {\n    return 1;\n}\n";
    open(&files(&[("other.peep", other), ("main.peep", main)]));
    let hover = |line, character| {
        let shown = at("textDocument/hover", line, character, json!({})).result;
        shown.expect("hover answers")["contents"]["value"].clone()
    };
    let definition = |line, character| {
        let found = at("textDocument/definition", line, character, json!({})).result;
        found.expect("definition answers")
    };
    // `Positive` in `println(Positive(5), ...)`.
    let copy = hover(6, 12);
    let copy = copy.as_str().expect("a call's copy has a hover");
    assert!(
        copy.contains("fn Positive(const n: i32 = 5) -> bool\n\n// from\n"),
        "{copy}"
    );
    assert_eq!(definition(6, 12), location("src/main.peep", 2, 3, 11));
    // `Value` in `other::Value()`, declared in the other page file.
    assert_eq!(definition(6, 32), location("src/other.peep", 0, 3, 8));
    // `return`, a keyword: its doc, declared nowhere.
    let keyword = hover(3, 4);
    let keyword = keyword.as_str().expect("a keyword has a hover");
    assert!(keyword.starts_with("```peeper\nreturn\n```"), "{keyword}");
    assert_eq!(definition(3, 4), Value::Null);
    // `println`, a built-in name, declared nowhere, and `Replace`,
    // declared in the bundled core library.
    assert!(hover(6, 4).is_string());
    assert_eq!(definition(6, 4), Value::Null);
    assert!(hover(8, 12).is_string());
    // The libraries are under `LIBRARY_ROOT`, `/`, as in the page's wasm;
    // on Windows that has no drive, so no URI names them.
    if cfg!(unix) {
        let library = Url::from_file_path("/core/src/memory.peep").expect("an absolute path");
        assert_eq!(definition(8, 12)["uri"], library.as_str());
    }
    // Nothing on the empty last line.
    let empty = at("textDocument/hover", 10, 0, json!({}));
    assert_eq!(empty.result, Some(Value::Null));
}

/// References, rename and tokens on the page's server read the facts its
/// check kept: a name's places in both page files; a rename of them, and
/// one of a bundled library's constant refused; and each name of a line
/// with what it stands for.
#[test]
fn a_place_answers_references_rename_and_tokens() {
    let main = "import \"playground:other\";\n\
        fn main() {\n    let input = Stdin;\n    let one = other::Value() + other::Value();\n}\n";
    let other = "fn Value() -> i32 {\n    return 1;\n}\n";
    open(&files(&[("other.peep", other), ("main.peep", main)]));
    let references = at(
        "textDocument/references",
        3,
        21,
        json!({ "context": { "includeDeclaration": true } }),
    );
    let mut found: Vec<String> = (references.result.expect("references answer"))
        .as_array()
        .expect("a list")
        .iter()
        .map(Value::to_string)
        .collect();
    found.sort();
    let mut expected: Vec<String> = [
        location("src/main.peep", 3, 21, 26),
        location("src/main.peep", 3, 38, 43),
        location("src/other.peep", 0, 3, 8),
    ]
    .iter()
    .map(Value::to_string)
    .collect();
    expected.sort();
    assert_eq!(found, expected);

    let rename = at("textDocument/rename", 3, 21, json!({ "newName": "Count" }));
    let changes = rename.result.expect("a rename edits")["changes"].clone();
    let edits: usize = (changes.as_object().expect("edits by file").values())
        .map(|edits| edits.as_array().expect("a file's edits").len())
        .sum();
    assert_eq!(edits, 3);
    let refused = at("textDocument/rename", 2, 16, json!({ "newName": "Input" }));
    let refused = refused.error.expect("a library's name is not renamed");
    assert!(
        refused.message.contains("outside this project"),
        "{refused:?}"
    );

    let params = json!({ "textDocument": { "uri": page_uri("src/main.peep") } });
    let tokens = ask("textDocument/semanticTokens/full", params).result;
    let data = tokens.expect("tokens answer")["data"].clone();
    let data: Vec<u64> = serde_json::from_value(data).expect("numbers");
    // Each token is five numbers, its line counted from the one before.
    let mut line = 0;
    let mut on_line_2 = Vec::new();
    for token in data.chunks(5) {
        line += token[0];
        if line == 2 {
            on_line_2.push((token[3], token[4]));
        }
    }
    let variable = 10; // its place in the legend (`lsp` convert::TOKEN_TYPES)
    assert_eq!(on_line_2, [(variable, 0), (variable, 1)]);
}

/// The files a page gives for `program`: its peeper.toml and sources.
fn page_files(program: &TestProgram) -> HashMap<String, String> {
    let sources =
        (program.sources.iter()).map(|(file, text)| (format!("src/{file}"), text.clone()));
    sources
        .chain([(MANIFEST.to_string(), program.manifest())])
        .collect()
}

/// All that `run` wrote to `stream`.
fn written(run: &compile::Interpreted, stream: Stream) -> Vec<u8> {
    let pieces = run.output.iter().filter(|piece| piece.stream == stream);
    pieces.flat_map(|piece| piece.text.clone()).collect()
}

/// What the program of the one file `text` does when interpreted.
fn interpreted(text: &str) -> compile::Interpreted {
    let program = loaded(files(&[("main.peep", text)]));
    let target = Machine::named(TARGET).expect("the target is a machine");
    let (results, interpreted) = compile::interpret(&program, target);
    interpreted.unwrap_or_else(|| {
        let reported = compile::reported(&program, &results);
        let errors: Vec<_> = reported.iter().map(|found| &found.message).collect();
        panic!("the program has errors: {errors:?}")
    })
}

/// Every test program that runs runs here too, from text as a page gives
/// it, with no backend, and writes and exits as beside it; a page's
/// libraries are at `/`, written `<libraries>/` beside it. The command
/// line's test compares that with the compiled program byte for byte.
#[test]
fn test_programs_run_here_as_expected() {
    let mut failures = Vec::new();
    let mut ran = 0;
    for program in test_programs::all() {
        if program.mode != Mode::Run || program.library {
            continue;
        }
        let name = &program.name;
        let target = program.target.as_deref().unwrap_or(TARGET);
        let target = Machine::named(target).expect("the target is a machine");
        let loaded = loaded(page_files(&program));
        let (results, interpreted) = compile::interpret(&loaded, target);
        let Some(interpreted) = interpreted else {
            if !program.has_errors() {
                let reported = compile::reported(&loaded, &results);
                let errors: Vec<_> = reported.iter().map(|d| d.message.clone()).collect();
                failures.push(format!("{name}: did not start: {errors:?}"));
            }
            continue;
        };
        ran += 1;
        let stdout = String::from_utf8_lossy(&written(&interpreted, Stream::Stdout)).into_owned();
        let stderr = written(&interpreted, Stream::Stderr);
        let stderr =
            String::from_utf8_lossy(&stderr).replace("\n  - at /", "\n  - at <libraries>/");
        if interpreted.exit_code != program.exit_code {
            failures.push(format!(
                "{name}: exit code {}\n{stderr}",
                interpreted.exit_code
            ));
        }
        if stdout != program.expected("out") {
            failures.push(format!("{name}: stdout differs\n{stdout}"));
        }
        if stderr != program.expected("err") {
            failures.push(format!("{name}: stderr differs\n{stderr}"));
        }
    }
    assert!(ran > 0, "no run test programs");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn a_program_with_a_syntax_hole_does_not_start() {
    let text = "fn Half( {\n}\n\nfn main() {\n    let x: i32 = true;\n}\n";
    let program = loaded(files(&[("main.peep", text)]));
    let target = Machine::named(TARGET).expect("the target is a machine");
    let (results, interpreted) = compile::interpret(&program, target);
    assert!(interpreted.is_none());
    // Only the syntax error is reported until the hole is filled.
    let reported: Vec<&str> = (compile::reported(&program, &results).iter())
        .map(|diagnostic| diagnostic.code.id)
        .collect();
    assert!(
        reported.iter().all(|code| code.starts_with('P')),
        "{reported:?}"
    );
}

#[test]
fn a_program_that_keeps_changing_streams_makes_few_pieces_and_keeps_its_text() {
    let run = interpreted(
        "import \"core:global\";\nfn main() {\n    for {\n        unsafe global::Write(global::Stderr, c\"a\", 1);\n        unsafe global::Write(global::Stdout, c\"b\", 1);\n    }\n}\n",
    );
    assert!(run.output.len() <= 10_001, "{} pieces", run.output.len());
    let bytes: usize = run.output.iter().map(|piece| piece.text.len()).sum();
    assert!(bytes >= 1 << 20, "{bytes} bytes");
    let last = run.output.last().expect("it printed");
    assert!(last.text.starts_with(b"panic: this printed more than"));
}

#[test]
fn a_program_that_prints_forever_stops_with_what_it_printed() {
    let run = interpreted("fn main() {\n    for {\n        println(1);\n    }\n}\n");
    assert_eq!(run.exit_code, 101);
    assert!(
        written(&run, Stream::Stdout).len() <= 1 << 20
            && written(&run, Stream::Stdout).starts_with(b"1\n1\n")
    );
    let stderr = String::from_utf8_lossy(&written(&run, Stream::Stderr)).into_owned();
    assert!(
        stderr.starts_with("panic: this printed more than 1048576 bytes\n  - at src/main.peep:3:9"),
        "{stderr}"
    );
}

#[test]
fn a_function_outside_peeper_stops_the_run_by_its_name() {
    let run = interpreted(
        "#[extern(\"puts\")]\nfn puts(text: &cstr) -> i32;\nfn main() {\n    println(1);\n    unsafe puts(c\"a\");\n}\n",
    );
    assert_eq!(
        (run.exit_code, &written(&run, Stream::Stdout)[..]),
        (101, &b"1\n"[..])
    );
    let stderr = String::from_utf8_lossy(&written(&run, Stream::Stderr)).into_owned();
    assert!(
        stderr.starts_with("panic: `puts` is outside Peeper, so it cannot run here\n"),
        "{stderr}"
    );
}

#[test]
fn memory_a_program_gets_wrong_stops_it() {
    let header = "#[extern(\"malloc\")]\nfn malloc(size: usize) -> *i32;\n\
                  #[extern(\"free\")]\nfn release(block: rawptr);\n";
    let twice = format!(
        "{header}fn main() {{\n    unsafe let block = malloc(4);\n    unsafe release(block);\n    unsafe release(block);\n}}\n"
    );
    let stderr = written(&interpreted(&twice), Stream::Stderr);
    assert!(stderr.starts_with(b"panic: this frees memory that is not allocated\n"));

    let huge = format!(
        "{header}fn main() -> i32 {{\n    unsafe let block = malloc(4000000000);\n    if block == none {{\n        return 7;\n    }}\n    return 0;\n}}\n"
    );
    assert_eq!(
        interpreted(&huge).exit_code,
        7,
        "no memory gives null, as C does"
    );

    let forged_range = "fn main() {\n    let mut words: [3]u64 = [21474836480, 0, 0];\n    let forged = @words as *range[i32];\n    unsafe let values: [2]i32 = [forged.*...];\n    println(values[0]);\n}\n";
    let stderr = written(&interpreted(forged_range), Stream::Stderr);
    assert!(
        stderr.starts_with(b"panic: division by zero\n"),
        "bytes a raw pointer gives are not checked as a range made by code"
    );

    let ended = "fn same(p: *i32) -> *i32 {\n    return p;\n}\nfn gives() -> *i32 {\n    let mut n = 5;\n    return same(@n);\n}\nfn main() {\n    unsafe println(gives().*);\n}\n";
    assert_eq!(
        written(&interpreted(ended), Stream::Stdout),
        b"5\n",
        "only a constant's run ends memory: a program's reads what is there, as native code does"
    );

    let forged_address = "struct Two { first: i64, second: i64 }\nfn main() {\n    let mut word: u64 = 18446744073709551615;\n    let forged = @word as **Two;\n    unsafe println(forged.*.*.second);\n}\n";
    let stderr = written(&interpreted(forged_address), Stream::Stderr);
    assert!(stderr.starts_with(b"panic: this reads or writes memory the program does not own\n"));
}

#[test]
fn recursion_past_the_stack_stops_as_a_panic() {
    let run = interpreted(
        "fn f(n: i32) -> i32 {\n    return f(n + 1) + 1;\n}\nfn main() {\n    f(0);\n}\n",
    );
    assert_eq!(run.exit_code, 101);
    assert!(written(&run, Stream::Stderr).starts_with(b"panic: this went 100000 calls deep\n"));
}

#[test]
fn exit_ends_a_program_with_its_code_and_keeps_its_output() {
    let run = interpreted(
        "import \"core:global\";\nfn main() {\n    unsafe global::Write(global::Stderr, c\"bad\\n\", 4);\n    println(1.5, -7i128);\n    unsafe global::Exit(3);\n    println(2);\n}\n",
    );
    assert_eq!(run.exit_code, 3);
    assert_eq!(written(&run, Stream::Stdout), b"1.5 -7\n");
    assert_eq!(written(&run, Stream::Stderr), b"bad\n");

    let negative = interpreted("fn main() -> i32 {\n    return -1;\n}\n");
    assert_eq!(
        negative.exit_code, 255,
        "the low 8 bits, as Linux gives them"
    );
}

#[test]
fn a_size_past_any_block_gives_null_and_a_negative_length_fails() {
    let run = interpreted(
        "#[extern(\"malloc\")]\nfn allocate(size: i64) -> *u8;\n\
         #[extern(\"calloc\")]\nfn cleared(count: i64, size: i64) -> *u8;\n\
         fn main() {\n    let negative: i64 = -1;\n    let huge: i64 = 1;\n    \
         unsafe println(allocate(negative) == none, cleared(negative, 1) == none);\n    \
         unsafe println(allocate(huge << 62) == none);\n    \
         let length: i32 = -1;\n    \
         let mut buffer: [3]u8 = [0, 0, 0];\n    \
         unsafe println(Write(Stdout, c\"x\", length), Read(Stdin, @buffer[0], length));\n}\n",
    );
    assert_eq!(run.exit_code, 0);
    assert_eq!(written(&run, Stream::Stdout), b"true true\ntrue\n-1 -1\n");
}

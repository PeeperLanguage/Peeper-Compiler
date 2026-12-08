use super::*;
use test_programs::Mark;
use test_programs::Mode;
use test_programs::TestProgram;

/// The project named playground of the files `entries`, each a path in `src`
/// and its text.
fn files(entries: &[(&str, &str)]) -> HashMap<String, String> {
    let sources = entries
        .iter()
        .map(|&(name, text)| (format!("src/{name}"), text.to_string()));
    let manifest = (MANIFEST.to_string(), "name = \"playground\"\n".to_string());
    sources.chain([manifest]).collect()
}

const MANIFEST: &str = manifest::FILE_NAME;

/// What `files` load to, when their peeper.toml gives a project.
fn loaded(files: HashMap<String, String>) -> model::program::Program {
    let project = project_of(&files).expect("the files are a project");
    load(&project, files)
}

#[test]
fn an_entry_names_the_file_and_counts_utf16_columns() {
    // `𝄞` is two UTF-16 units, and the error's column is after it.
    let text =
        "import \"playground:other\";\nfn main() {\n    let a = c\"𝄞\"; other::Missing();\n}\n";
    let found = check(files(&[
        ("main.peep", text),
        ("other.peep", "fn Used() {}\n"),
    ]));
    let start = json!({ "line": 3, "column": 27 });
    let end = json!({ "line": 3, "column": 34 });
    let message = "unknown name `Missing` in module `other`";
    let expected = json!([{
        "severity": "error",
        "code": "T0002",
        "message": message,
        "place": { "file": "src/main.peep", "start": start, "end": end, "message": "" },
        "related": [],
    }]);
    assert_eq!(found, expected);
}

#[test]
fn an_entry_keeps_the_help_and_the_other_places() {
    // The reason a constant failed is at the loop, not at the constant.
    let text = "fn spin() -> i64 {\n    let mut t: i64 = 0;\n    \
        for i in 0..100000000000i64 {\n        t = t + 1;\n    }\n    return t;\n}\n\
        const X: i64 = spin();\nfn main() {}\n";
    let found = check(files(&[("main.peep", text)]));
    let related = &found[0]["related"][0];
    assert_eq!(related["message"], "this ran more than 1000000 steps");
    assert_eq!(related["start"], json!({ "line": 3, "column": 14 }));

    let text = "fn main() {\n    let value = 1;\n    let other = valeu;\n}\n";
    let found = check(files(&[("main.peep", text)]));
    let message = found[0]["message"].as_str().expect("a message is text");
    assert!(message.contains("help: "), "{message}");
}

#[test]
fn a_message_names_a_file_as_the_page_does() {
    let text = "import \"playground:othr\";\nfn main() {}\n";
    let found = check(files(&[("main.peep", text)]));
    let message = found[0]["message"].as_str().expect("a message is text");
    assert!(
        message.starts_with("module not found: src/othr.peep"),
        "{message}"
    );
}

#[test]
fn a_clean_program_has_no_entries() {
    let text = "fn main() {\n    println(1);\n}\n";
    assert_eq!(check(files(&[("main.peep", text)])), json!([]));
}

#[test]
fn a_failed_build_prints_as_the_terminal_does_and_does_not_start() {
    // The text, with the codes that color it taken out.
    fn plain(colored: &str) -> String {
        let mut parts = colored.split('\u{1b}');
        let first = parts.next().unwrap_or_default().to_string();
        parts.fold(first, |text, part| {
            text + part.split_once('m').map_or(part, |(_, rest)| rest)
        })
    }

    let text = "fn main() {\n    let total: i32 = true;\n    println(total);\n}\n";
    let found = run(files(&[("main.peep", text)]));
    let expected = "[T0001]: mismatched types: expected `i32`, found `bool`\n  \
        --> src/main.peep:2:22\n  | \n1 | fn main() {\n2 |     let total: i32 = true;\n  \
        |                      ^^^^\n  | \n  \
        = help: add `as i32` to convert, which can change the value\n  | \n\
        2 |     let total: i32 = true as i32;\n\nCompilation failed with 1 error(s)\n";
    let printed = found["diagnostics"].as_str().expect("diagnostics are text");
    assert_eq!(plain(printed), expected);
    assert!(printed.contains("\u{1b}[1;31m[T0001]"), "{printed}");
    assert_eq!(found["run"], Value::Null);
}

#[test]
fn a_syntax_error_the_parser_read_past_does_not_start() {
    let text = "fn main() {\n    println(1)\n}\n";
    let found = run(files(&[("main.peep", text)]));
    let printed = found["diagnostics"].as_str().expect("diagnostics are text");
    assert!(printed.contains("[P0002]"), "{printed}");
    assert_eq!(found["run"], Value::Null);
}

#[test]
fn a_warning_stays_apart_from_what_the_program_prints() {
    let text = "fn main() {\n    println(1);\n    return;\n    println(2);\n}\n";
    let found = run(files(&[("main.peep", text)]));
    let diagnostics = found["diagnostics"].as_str().expect("diagnostics are text");
    assert!(
        diagnostics.contains("Compilation succeeded with 1 warning(s)"),
        "{diagnostics}"
    );
    assert_eq!(
        found["run"]["output"],
        json!([{ "stream": "stdout", "text": "1\n" }])
    );
}

/// A library has no `main`: a run says so, as `peeper run` does, rather
/// than showing nothing.
#[test]
fn a_library_does_not_run() {
    let mut files = files(&[("tools.peep", "fn Tool() -> i32 { return true; }\n")]);
    let manifest = "name = \"playground\"\nbuild = \"lib\"\n".to_string();
    files.insert(MANIFEST.to_string(), manifest);
    let message =
        "`playground` is a library (`build = \"lib\"`), so it has no `main` to build or run";
    assert_eq!(
        run(files.clone()),
        json!({ "diagnostics": message, "run": null })
    );
    // Checked, it shows its errors.
    assert_eq!(check(files)[0]["code"], "T0001");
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
    let found = check(files(&[(
        "main.peep",
        &format!("{imports}fn main() {{}}\n"),
    )]));
    let errors: Vec<&Value> = (found.as_array().expect("a list"))
        .iter()
        .filter(|diagnostic| diagnostic["severity"] == "error")
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
}

/// The files a page gives for `program`: its peeper.toml and sources.
fn page_files(program: &TestProgram) -> HashMap<String, String> {
    let sources =
        (program.sources.iter()).map(|(file, text)| (format!("src/{file}"), text.clone()));
    sources
        .chain([(MANIFEST.to_string(), program.manifest())])
        .collect()
}

/// Every test program that is checked reports here what it does on the
/// command line: each diagnostic marked, at its line.
#[test]
fn test_programs_check_here_as_marked() {
    let mut failures = Vec::new();
    let mut checked = 0;
    for program in test_programs::all() {
        if program.mode != Mode::Check || program.target.is_some() {
            continue;
        }
        let found = check(page_files(&program));
        let reported: Vec<Mark> = (found.as_array().expect("a check gives a list").iter())
            .map(|entry| {
                let severity = entry["severity"].as_str().expect("a severity");
                let code = entry["code"].as_str().expect("a code");
                let message = entry["message"].as_str().expect("a message");
                let message = message.lines().next().unwrap_or_default();
                let place = &entry["place"];
                let file = place["file"].as_str().expect("a file");
                Mark {
                    file: file.strip_prefix("src/").unwrap_or(file).to_string(),
                    line: place["start"]["line"].as_u64().expect("a line") as usize,
                    text: format!("{severity}[{code}]: {message}"),
                }
            })
            .collect();
        let marked: Vec<Mark> = (program.marks.iter())
            .filter(|mark| mark.is_diagnostic())
            .cloned()
            .collect();
        for problem in test_programs::mismatches(&marked, &reported) {
            failures.push(format!("{}: {problem}", program.name));
        }
        checked += 1;
    }
    assert!(checked > 0, "no checked test programs");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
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
        let (results, interpreted) = compile::interpret(&loaded(page_files(&program)), target);
        let Some(interpreted) = interpreted else {
            if !program.has_errors() {
                let errors: Vec<_> = results.diagnostics().map(|d| d.message.clone()).collect();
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
        let errors: Vec<_> = results.diagnostics().map(|found| &found.message).collect();
        panic!("the program has errors: {errors:?}")
    })
}

#[test]
fn a_program_with_a_syntax_hole_does_not_start() {
    let text = "fn Half( {\n}\n\nfn main() {\n    let x: i32 = true;\n}\n";
    let program = loaded(files(&[("main.peep", text)]));
    let target = Machine::named(TARGET).expect("the target is a machine");
    let (results, interpreted) = compile::interpret(&program, target);
    assert!(interpreted.is_none());
    let codes = |found: &mut dyn Iterator<Item = &Diagnostic>| -> Vec<&'static str> {
        found.map(|diagnostic| diagnostic.code.id).collect()
    };
    // Checked, so an editor can ask about it, but only the syntax error is
    // reported until the hole is filled.
    assert!(program.checkable);
    assert!(codes(&mut results.diagnostics()).contains(&"T0001"));
    let reported = codes(&mut compile::reported(&program, &results).iter());
    assert!(
        reported.iter().all(|code| code.starts_with('P')),
        "{reported:?}"
    );
}

#[test]
fn output_keeps_the_order_it_was_written_in() {
    let text = "import \"core:global\";\nfn main() {\n    global::Write(global::Stderr, c\"a\", 1);\n    println(1);\n    println(2);\n    global::Write(global::Stderr, c\"b\", 1);\n}\n";
    let found = run(files(&[("main.peep", text)]));
    let expected = json!([
        { "stream": "stderr", "text": "a" },
        { "stream": "stdout", "text": "1\n2\n" },
        { "stream": "stderr", "text": "b" },
    ]);
    assert_eq!(found["run"]["output"], expected);
}

#[test]
fn a_program_that_keeps_changing_streams_makes_few_pieces_and_keeps_its_text() {
    let run = interpreted(
        "import \"core:global\";\nfn main() {\n    for {\n        global::Write(global::Stderr, c\"a\", 1);\n        global::Write(global::Stdout, c\"b\", 1);\n    }\n}\n",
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
        "#[extern(\"puts\")]\nfn puts(text: &cstr) -> i32;\nfn main() {\n    println(1);\n    puts(c\"a\");\n}\n",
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
        "{header}fn main() {{\n    let block = malloc(4);\n    release(block);\n    release(block);\n}}\n"
    );
    let stderr = written(&interpreted(&twice), Stream::Stderr);
    assert!(stderr.starts_with(b"panic: this frees memory that is not allocated\n"));

    let huge = format!(
        "{header}fn main() -> i32 {{\n    let block = malloc(4000000000);\n    if block == none {{\n        return 7;\n    }}\n    return 0;\n}}\n"
    );
    assert_eq!(
        interpreted(&huge).exit_code,
        7,
        "no memory gives null, as C does"
    );

    let forged_range = "fn main() {\n    let mut words = [3]u64{21474836480, 0, 0};\n    let forged = @words as *range[i32];\n    let values = [2]i32{forged.*...};\n    println(values[0]);\n}\n";
    let stderr = written(&interpreted(forged_range), Stream::Stderr);
    assert!(
        stderr.starts_with(b"panic: division by zero\n"),
        "bytes a raw pointer gives are not checked as a range made by code"
    );

    let ended = "fn same(p: *i32) -> *i32 {\n    return p;\n}\nfn gives() -> *i32 {\n    let mut n = 5;\n    return same(@n);\n}\nfn main() {\n    println(gives().*);\n}\n";
    assert_eq!(
        written(&interpreted(ended), Stream::Stdout),
        b"5\n",
        "only a constant's run ends memory: a program's reads what is there, as native code does"
    );

    let forged_address = "struct Two { first: i64, second: i64 }\nfn main() {\n    let mut word: u64 = 18446744073709551615;\n    let forged = @word as **Two;\n    println(forged.*.*.second);\n}\n";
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
        "import \"core:global\";\nfn main() {\n    global::Write(global::Stderr, c\"bad\\n\", 4);\n    println(1.5, -7i128);\n    global::Exit(3);\n    println(2);\n}\n",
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
         println(allocate(negative) == none, cleared(negative, 1) == none);\n    \
         println(allocate(huge << 62) == none);\n    \
         let length: i32 = -1;\n    \
         let mut buffer = [3]u8{0, 0, 0};\n    \
         println(Write(Stdout, c\"x\", length), Read(Stdin, @buffer[0], length));\n}\n",
    );
    assert_eq!(run.exit_code, 0);
    assert_eq!(written(&run, Stream::Stdout), b"true true\ntrue\n-1 -1\n");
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
    let printed = broken["diagnostics"]
        .as_str()
        .expect("diagnostics are text");
    assert!(printed.contains("missing"), "{printed}");

    // No `main`, and then no entry file at all.
    let no_main = run(files(&[("main.peep", "fn other() {}\n")]));
    assert_eq!(no_main["run"], Value::Null);
    let printed = no_main["diagnostics"]
        .as_str()
        .expect("diagnostics are text");
    assert!(printed.contains("[M0006]"), "{printed}");
    let no_file = run(files(&[("other.peep", "fn other() {}\n")]));
    assert_eq!(no_file["run"], Value::Null);
    let printed = no_file["diagnostics"]
        .as_str()
        .expect("diagnostics are text");
    assert!(printed.contains("Compilation failed"), "{printed}");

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
    assert_eq!(check(project.clone()), json!([]));
    assert_eq!(run(project.clone())["run"]["output"][0]["text"], "8\n");

    project.insert(MANIFEST.to_string(), "name = \"other\"\n".to_string());
    assert_eq!(
        check(project)[0]["code"],
        "M0003",
        "the old name is unknown now"
    );
}

#[test]
fn a_file_outside_src_cannot_be_imported() {
    let mut project = files(&[("main.peep", "import \"playground:notes\";\nfn main() {}\n")]);
    project.insert("notes.peep".to_string(), "fn Of() {}\n".to_string());
    assert_eq!(check(project)[0]["code"], "M0001");
}

#[test]
fn a_manifest_that_gives_no_project_is_reported_on_itself() {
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
    for (text, wanted) in cases {
        let mut project = files(&[("main.peep", "fn main() {}\n")]);
        project.insert(MANIFEST.to_string(), text.to_string());

        let found = check(project.clone());
        let [entry] = found.as_array().expect("a check gives a list").as_slice() else {
            panic!("{text}: {found}");
        };
        let message = entry["message"].as_str().expect("an entry has a message");
        assert!(message.starts_with(wanted), "{text}: {message}");
        assert_eq!(entry["severity"], "error");
        assert_eq!(entry["place"]["file"], "peeper.toml");

        let ran = run(project);
        assert_eq!(ran["diagnostics"], message, "a run says the same");
        assert_eq!(ran["run"], Value::Null);
    }
}

#[test]
fn a_project_needs_its_manifest() {
    let mut project = files(&[("main.peep", "fn main() {}\n")]);
    project.remove(MANIFEST);
    assert_eq!(
        check(project)[0]["message"],
        "no peeper.toml in this project"
    );
}

/// Hover and go to definition at a place: a call's copy shows the type it
/// gives, a keyword its doc, and a name is declared in a page file. A
/// built-in name is declared nowhere, and a declaration in a bundled
/// library the page does not have is no place either.
#[test]
fn a_place_answers_hover_and_definition() {
    let main = "import \"playground:other\";\nimport \"core:memory\";\n\
        fn Positive<T>(const n: T) -> bool {\n    return n > 0;\n}\n\
        fn main() {\n    println(Positive(5), other::Value());\n    let mut x = 1;\n    \
        memory::Replace(i32, &mut x, 2);\n}\n";
    let other = "fn Value() -> i32 {\n    return 1;\n}\n";
    let pages = files(&[("main.peep", main), ("other.peep", other)]);
    let at = |line, column| {
        at_place(
            pages.clone(),
            ("src/main.peep", line, column),
            Ask::HoverAndDefinition,
        )
    };
    let place = |file: &str, line: usize, start: usize, end: usize| {
        let start = json!({ "line": line, "column": start });
        let end = json!({ "line": line, "column": end });
        json!({ "file": file, "start": start, "end": end })
    };
    // `Positive` in `println(Positive(5), ...)`.
    let copy = at(7, 13);
    let hover = copy["hover"].as_str().expect("a call's copy has a hover");
    assert!(
        hover.contains("fn Positive(const n: i32 = 5) -> bool\n\n// from\n"),
        "{hover}"
    );
    assert_eq!(copy["definition"], place("src/main.peep", 3, 4, 12));
    // `Value` in `other::Value()`, declared in the other page file.
    assert_eq!(at(7, 33)["definition"], place("src/other.peep", 1, 4, 9));
    // `return`, a keyword: its doc, declared nowhere.
    let keyword = at(4, 5);
    let hover = keyword["hover"].as_str().expect("a keyword has a hover");
    assert!(hover.starts_with("```peeper\nreturn\n```"), "{hover}");
    assert_eq!(keyword["definition"], Value::Null);
    // `println`, a built-in name, and `Replace`, declared in the bundled
    // core library.
    for (line, column) in [(7, 5), (9, 13)] {
        let library = at(line, column);
        assert!(library["hover"].is_string(), "{library}");
        assert_eq!(library["definition"], Value::Null, "{line}:{column}");
    }
    // Nothing on the empty last line.
    assert_eq!(at(11, 1), json!({ "hover": null, "definition": null }));
}

/// References, rename and tokens read the facts of a compile that keeps
/// them: a name's places in both page files; a rename of them, and one of
/// a bundled library's constant refused, as the page does not have it;
/// and each name of a line with what it stands for.
#[test]
fn a_place_answers_references_rename_and_tokens() {
    let main = "import \"playground:other\";\n\
        fn main() {\n    let input = Stdin;\n    let one = other::Value() + other::Value();\n}\n";
    let other = "fn Value() -> i32 {\n    return 1;\n}\n";
    let pages = files(&[("main.peep", main), ("other.peep", other)]);
    let at = |line, column, ask| at_place(pages.clone(), ("src/main.peep", line, column), ask);
    let place = |file: &str, line: usize, start: usize, end: usize| {
        let start = json!({ "line": line, "column": start });
        let end = json!({ "line": line, "column": end });
        json!({ "file": file, "start": start, "end": end })
    };
    let value = [
        place("src/main.peep", 4, 22, 27),
        place("src/main.peep", 4, 39, 44),
        place("src/other.peep", 1, 4, 9),
    ];
    assert_eq!(at(4, 22, Ask::References)["references"], json!(value));
    assert_eq!(at(4, 22, Ask::Rename("Count"))["rename"], json!(value));
    let refused = at(3, 17, Ask::Rename("Input"));
    let refused = refused["refused"]
        .as_str()
        .expect("a library's name is not renamed");
    assert!(refused.contains("outside this project"), "{refused}");
    let tokens = tokens(pages.clone(), "src/main.peep");
    let on_line_3: Vec<(&str, bool)> = (tokens["tokens"].as_array().unwrap().iter())
        .filter(|token| token["start"]["line"] == 3)
        .map(|token| (token["type"].as_str().unwrap(), token["readonly"] == true))
        .collect();
    assert_eq!(on_line_3, [("variable", false), ("variable", true)]);
}

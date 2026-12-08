# Design page: one handler for the language server and the playground

Status: **done 2026-12-09**, approved 2026-12-08 with the three picks of
section 9. Step 9 of
[target-architecture.md](target-architecture.md).

## 1. The problem

Two editors speak to the compiler, in two protocols, with two answers to
each request.

- **The playground speaks its own JSON.** `crates/driver/browser/src/main.rs`
  (438 lines) answers `check`, `run`, `at_place` and `tokens`, and encodes
  each answer itself: `diagnostics_json` (`:399`), `completion_json` (`:359`),
  `place_json` and `position` (`:350`, `:432`), and the semantic token names
  in `tokens` (`:306`). The language server encodes the same answers in
  `lsp/src/convert.rs` (`lsp_diagnostics`, `range`, `semantic_tokens`) and
  `server/requests.rs` (`completion_items`). Each pair can drift, and the
  website keeps a third copy of the shapes (`lib/compiler/checker.ts`, 95
  lines).
- **The playground keeps nothing.** The page starts a new wasm instance for
  every request (`lib/compiler/check-worker.ts`, `run`), and each request
  loads and compiles the whole program, the bundled library too. On a
  463-line program (`test_programs/interfaces/run_long_interface_copy_chain.peep`,
  wasm build, median of five), a check takes 23.5 ms, semantic tokens 34.3
  ms and references 24.4 ms, so a keystroke and the next cursor move cost
  about 80 ms of compiles of the same text. The language server, for the
  same edit, checks the declarations that changed and reads kept facts.
- **The features differ.** The playground has no quick fixes or fix-all
  (`requests.rs:58`, `answer_code_actions`); the language server has no run.

The language server is not tied to its process: the `lsp` crate already
builds for `wasm32-wasip1`, and `project::load` already reads open files
before the disk and starts no threads on wasm (`project/src/lib.rs:285`,
`loading.rs:126`). What ties it are four places:

1. **It sends through a connection.** `Server` holds `&Connection`
   (`server.rs:21`) and writes diagnostics (`sync.rs:265`) and the token
   refresh (`sync.rs:116`) itself; the stdio loop owns the debounce wait
   (`lib.rs:111-143`).
2. **It finds a project on the disk.** `project_of` looks for
   `peeper.toml` with `is_file` (`sync.rs:149`), and `project::find` reads
   it with `std::fs` (`project/src/lib.rs:107`, `manifest.rs:65`), even when
   the editor holds an unsaved `peeper.toml`.
3. **It finds the bundled libraries on the disk** (`project::find`'s
   `bundled_libraries`, `project/src/lib.rs:204`); the playground embeds them
   (`browser/build.rs`).
4. **Run is not a request.** The playground and the docs' runnable code
   (`lib/compiler/run-program.ts`) run a program through the browser
   checker's `run` (`main.rs:177`).

## 2. What stays true

- Every language server test and every fixture's `^` answers, unchanged.
- Each playground feature: diagnostics as you type, hover, definition,
  completion with snippets, references, highlight, rename and colors; Run
  and the docs' runnable code, with their terminal output.
- A program stuck in a loop at run time does not take the editor down; a
  stack overflow in the compiler loses nothing the page holds.

## 3. The design

### 3.1 A handler with no IO

`Server` loses its connection. It takes one message and gives back the
messages it sends for it: the response, any diagnostics, any refresh
request. `Server::check_pending` gives back the same. The debounce stays
the handler's decision: it says by when it wants `check_pending` called
(`Server::deadline`, as now); the transport keeps the time.

### 3.2 Projects read through the held texts

The server reads `peeper.toml` as it reads sources: the text it holds
first, the disk second. `project_of` finds the nearest folder whose
`peeper.toml` is held or on the disk, and `project::find` takes that text.
For the language server this also means an unsaved edit of `peeper.toml`
takes effect as typed, as an unsaved edit of a source file does.

### 3.3 Bundled libraries as data

`Server::new` takes the bundled packages, name to folder, instead of a
folder to search: the stdio transport reads them from the disk
(`bundled_libraries`), the wasm one from the embedded manifests
(`library_packages`, as `browser::project_of` does now). The wasm transport
also gives the server the embedded library texts, which it holds as it
holds open files, never closed. `open_files` becomes `texts`: the text the
server reads in place of the disk.

### 3.4 Two transports

- **Stdio** (`peeper lsp`): the loop of `lsp/src/lib.rs`, sending what each
  call gives back, waiting until `Server::deadline`.
- **Wasm** (`crates/driver/browser`): a reactor exporting one call that
  takes a message and gives back the messages and the wait in
  milliseconds. The page's worker keeps one instance for the editor, sends
  each message, and calls back after the wait. This replaces `main.rs`'s
  JSON protocol.

### 3.5 Run as a request

`peeper/run` takes the files of a project and answers what the browser
checker's `run` answers now: the diagnostics as a terminal shows them, and
the program's output and exit code. It is answered on a fresh instance:
Run and the docs' code start one, so a run stuck in a loop is ended by
ending its worker, and the editor's instance is not touched. It carries
its files, so the docs' code, which has no editor, needs no session.

### 3.6 The playground's client

A website module turns Monaco's provider calls into LSP requests and their
answers into Monaco's shapes: hover, definition, completion, references,
highlight, rename, code actions and semantic tokens; `publishDiagnostics`
becomes markers, and `workspace/semanticTokens/refresh` asks Monaco for
tokens again. It is written by hand: `monaco-languageclient` brings VS
Code's API layer, far larger than the mapping.

## 4. What this deletes

- The browser checker's JSON protocol: `check`, `at_place`, `tokens`,
  `diagnostics_json`, `completion_json`, `place_json`, `position` and their
  request parsing.
- The second encoding of diagnostics, completions, places and semantic
  tokens.
- The website's copy of the shapes (`checker.ts`) and its instance per
  request.

## 5. Hard cases

- **A stack overflow in the compiler** traps the instance. The worker
  starts a new one and sends it every file it holds; the first check after
  is a fresh compile.
- **A run that never ends** is in its own worker, which the page ends.
- **Paths.** The playground's files get `file:///playground/...` URIs;
  `canonical_path` only cleans an absolute path's text
  (`project/src/lib.rs:67`), so no disk is asked. A run keeps today's
  paths (`src/main.peep`), as its files come in its params.
- **A definition in a bundled library**, which the page has no model for:
  the client drops a place it has no model for, as the page does now.
- **Diagnostics of a file the page shows** come as `publishDiagnostics` by
  URI; the inline view reads them from the markers.

## 6. Measures

| | Before | Target | Done |
| --- | --- | --- | --- |
| Protocols between the compiler and editors | 2 | 1 | 1 |
| Encoders of diagnostics, completions, places and tokens | 2 each | 1 each | 1 each |
| Lines of `browser/src/main.rs` | 438 | the wasm binding and run only | 106 (`lib.rs`) |
| Compiles per keystroke and cursor move, 463-line program, playground | about 3 fresh (80 ms) | 1 reused check; requests that read facts compile nothing | 1 check after the wait (7.3 ms, was 23.5); hover 1.0 ms (was 5.5), references 0.5 ms (was 24.4), tokens 5.7 ms (was 34.3) |
| Features the language server and the playground differ in | 2 (quick fixes, run) | 0 | 0 |

The wasm file grew from 2.35 MB to 3.06 MB (783 KB to 974 KB
gzipped). The website's client took 145 more lines than the old one, for
quick fixes, restarting after a crash and the LSP shapes it reads.

## 7. How it is checked

- The language server tests call the handler directly instead of through a
  memory connection.
- The wasm smoke test (`browser/smoke.mjs`) speaks LSP to one instance:
  open, change, hover, references, rename, tokens, code actions, and a
  `peeper/run` on a second.
- The playground in a browser: each feature of section 2.

## 8. Order

1. **The handler with no IO** (3.1), with projects and libraries read
   through held texts (3.2, 3.3); the stdio transport keeps every test
   passing.
2. **Run as a request** (3.5).
3. **The wasm transport** (3.4) and its smoke test; the JSON protocol goes.
4. **The website's client** (3.6), and Run and the docs' code on
   `peeper/run`.

Each part stops for review; part 4 is in the website repository.

## 9. To decide

1. An unsaved `peeper.toml` takes effect in the language server as typed
   (3.2). Pick: yes.
2. Run is a request of the one protocol, carrying its files (3.5). Pick:
   yes.
3. The playground's client is hand-written, not `monaco-languageclient`
   (3.6). Pick: hand-written.

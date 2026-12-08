# Design page: the compiler's target shape

Status: **proposal, 2026-12-06. Not approved, nothing built.** Once approved,
it replaces the type-table and reuse parts of [ir-design.md](ir-design.md).

## 1. The problem

A feature should say what it is, and work with every other feature through
general rules. Today a new type, or a new pair of features, changes shared
machinery.

A small example: `boxes` declares `fn Wrap<T>(value: T) -> Box<T>`, and the
modules `left` and `right` both call `boxes::Wrap(300)`. Each module has its
own type table, so each builds its own copy of `Wrap<i32>` and `Box<i32>`, and
the errors of a copy would be found once per module and filtered out again.
A fixture exists only to test this bookkeeping
(`test_programs/modules/run_generics_across_modules`).

The causes, from the code:

1. **One type table per module** (`check/src/base/tables.rs:1`). A type that
   crosses a module is rebuilt by `bring_in` (`tables.rs:321`), a 26-arm match
   over every type kind. Import code knows every type.
2. **Every type kind answers about 20 questions, each in its own match**:
   `substitute` (17 arms), `conversion` (15), text (13), `debug_type` (12),
   `holds_loans`, `holders_in`, `hash`, `borrows` (11 each), `layout` (10),
   `is_copy` (9), `could_be_same`, `held` (8), `constant_shape` and more. Most
   repeat "walk into the parts and combine". A new combination costs a large
   change: letting a struct hold references and slices touched 31 files
   (`aa320f3c`), letting arrays hold references 35 (`32a8a225`).
3. **The checker runs the rest of the pipeline.** `check/src/functions/bodies.rs`
   lowers, runs every flow pass and the interpreter, keeps their results
   (`TableWork::built_bodies`, `waiting_loan_checks`,
   `ModuleChecks::loan_summaries`) and decides which build reports errors
   (`build_function`'s `first`).
4. **A declaration's id is its module's place in program order**
   (`model/src/lib.rs:34`). A new import can renumber every id, so reuse keys
   are strings and `compile::run` has kept-in-place and moved-module logic.
5. **Phases after the checker need source files to report.** `flow` passes
   the source file through 18 parameters, and reads a variable's name back
   out of the source text (`flow/src/loans/errors.rs:95`).
6. **The editor keeps nothing.** Each hover makes a fresh checker
   (`editor/src/lib.rs`, `Found::check`). There is no table of where each name
   is used, so there is no rename, find-references or semantic highlighting.
7. **The playground speaks its own JSON** and starts a new instance for every
   request (`browser/src/main.rs:1`).

## 2. The goal as numbers

| Measure | Now | Target |
| --- | --- | --- |
| Functions a new type kind must be handled in (13 of them with no `_` arm) | about 21 | about 6 |
| Copies of `Wrap<i32>` in `run_generics_across_modules` | one per calling module | 1 |
| Lines of type-table machinery (`tables.rs`) | 549 | close to 0 |
| Crates the checker depends on among `lower`, `flow`, `eval` | 3 | 0 |
| Crates after lowering that can see checked types (`flow`, `eval`, `llvm` depend on `model`) | 3 | 0 |
| `flow` parameters that pass a source file | 18 | 0 |
| Declarations checked again after editing one function body | every one in that module | that one, and those whose reads changed |
| Declarations checked again after adding a comment | every one in that module | 0 |
| Declarations a warm hover checks | the one under the cursor and all it reads, fresh | 0 |
| Protocols between the compiler and editors | 2 (LSP, playground JSON) | 1 |
| Test fixtures run through the language server | a sweep with no expected output | all, with the same diagnostics as the CLI |
| Fields the checker holds (`Checker`, `TableWork`) | 10 + 9 | only what one declaration's check needs |
| Methods of `Checker` | 129 | measured at each step; most go in steps 3 to 5 |
| Crates that depend on `model`, which holds every phase's data | 12 | only those that read checked types |

Each step in section 5 measures its rows before and after. The last three
rows say whether the code got simpler, not only faster.

## 3. What must work

- `peeper check`, `build` and `run` for x86_64 and i686; `run -interpret`.
- Compile-time evaluation: a constant may call ordinary functions.
- The language server: diagnostics, quick fixes, hover, definition,
  completion, signature help, rename, find references, semantic
  highlighting, document highlights. It must work on unfinished code.
- The playground: the same features in a browser, plus run.
- Rust-style UI tests: marked errors, full printed output, editor answers.
- The same input always gives the same output.
- Fast compiles: the command line does no editor work.

## 4. The shape

```text
files ─▶ load: parse and resolve imports, in parallel ─▶ Program (read-only)
                                                            │
┌─ Session: owns every table below, by id ─────────────────────────────────┐
│ ids      DefId for each declaration key, never renumbered              │
│ types    one table for the session                                     │
│ results  checked(def)  copy(instance)  mir(instance)  loans(instance)  │
│          const_value(site)  facts(owner)  diagnostics(owner)           │
│ reads    what each result read, to tell when it is out of date         │
└──────────────────────────────────────────────────────────────────────────┘
      ▲ each phase asks the session for what it needs; only the session calls phases
      │
  check (one declaration) · lower (one instance) · flow (one MIR body) · eval · llvm
```

| Phase | Reads | Gives | Keeps between calls |
| --- | --- | --- | --- |
| load | files | modules: tree, imports, entries | nothing |
| check | one declaration's syntax; through the session: lookups, signatures, types, constant values | the checked declaration: signature or type, THIR, editor facts, diagnostics, reads | only the body it is building |
| lower | THIR, types, target | MIR with sizes, offsets, classes, loan holders, slot names and origins | nothing |
| flow | MIR, the loan summaries of callees | diagnostics, a loan summary | nothing |
| eval | MIR; callee MIR through the session | values, or a failure | nothing |
| llvm | MIR | object code | nothing |
| session | everything above, by id | answers to the drivers | every table |

A phase asks for what it needs through a small trait it defines itself
(`check::Demands`, `eval::Bodies`), and the session implements it. Crates
depend in one direction only.

**This is not the 2026-12-03 attempt.** That attempt gave the checker function
pointers, but the checker still ran `lower`, `flow` and `eval` in its own order
and kept their results. Here the results and the order move into the
session. The checker loses `built_bodies`, `waiting_loan_checks`, `copies`,
`copies_to_build`, `roots_too_deep`, `deferred_signatures`, `loan_summaries`,
`debug_types`, `own_table` and `brought`, along with the rule about which
build reports.

### 4.1 Identity

A declaration key is its module path and its declaration path (`Point`,
`Point::Sum`), plus a number for a second declaration of the same name. The
session turns each key into a `DefId(u32)` that never changes during the
session, and never reuses the id of a removed declaration. An instance is a
`DefId` plus its arguments, as `DeclarationCopy` is today. Module order only
orders reports.

### 4.2 Types

There is one table for the session. A declared type's id comes from its
declaration and arguments, so a local use and an imported use get the same
id, and import code knows no type. Structural types are interned by shape.
The table only grows (shortcut: rebuild it in long editor sessions once
measurement shows the growth matters).

Each type kind answers questions about **itself only**:

- its **parts**: the types and values it is made of;
- its **representation**: `Register(class)`, `Record` (parts at offsets),
  `Repeat { element, count }`, or `Nothing`. A struct, a range, `&str`, a
  slice and an interface value are all records;
- whether it is a loan, its own copy rule, and its text. Conversions between
  two types stay in `conversions.rs`.

Shared walks derive everything else: layout, how a value is held, loan
holders, `holds_loans`, constant shape, debug type, substitution, finding type
parameters, hash, `could_be_same`, open or not. An array of structs, a struct
holding a slice, or an imported generic struct inside an array all come from
the walks. No code names the pair.

### 4.3 Hard case: a type that needs a function's result

```peeper
fn twice(n: usize) -> usize {
    return n * 2;
}

const Width: usize = twice(3);

type Row = [Width]u8;
```

1. The session is asked for `Row`. `check` resolves `[Width]u8` and asks the
   session for the value of `Width`.
2. The session checks `Width`'s initializer, lowers it to MIR and runs it.
   The interpreter asks the session for `twice`'s MIR. The session checks
   `twice`'s body, lowers it, runs flow, and hands the MIR back.
3. The result is 6, so `Row` is `[6]u8`.

The session's stack holds `Row`, `Width` and `twice`. For
`const A = B; const B = A`, the session finds `A` already on its stack and
reports today's cycle error with the path.

When `* 2` becomes `* 3`, `twice`'s body changes. `Width` recorded that it ran
`twice`, so it is evaluated again, `Row` changes, and its readers are checked
again. When only a comment changes, nothing is checked again.

### 4.4 Generic copies

`left` and `right` both call `boxes::Wrap(300)`. The copy's key is `Wrap` with
`[i32]`, so there is one copy in the one table. The errors a copy's own check
finds belong to the copy. A report shows them once, with a label at the first
use in program order. That use is picked when the reports are gathered, not by
whichever check built the copy first, so the order of checking cannot change
the output. The limits of 64 and 256 copies stay, on the session's stack.

### 4.5 Types that point to themselves

In `struct Node { next: *Node }`, or `Pair<i32>` and `Holder` pointing to each
other, the type id exists before the fields are checked, because it comes from
the declaration. A pointer names it by that id. The placeholder handling for
pointers in `bring_in` goes away.

### 4.6 Diagnostics

```text
Origin      { owner: Owner, span: Span }   span counted from the owner's start
Owner       File(the file) | Declaration(DefId)
Diagnostic  { code, message, labels: [Label { at: Origin, message }], notes }
Note        { kind: Note | Help | Guess, text, fixes: [Fix { at: Origin, new_text }] }
```

`Code` carries the severity, as it does now. A file owns what is found
while it loads, before its module has an id, so `File` holds the file
itself (step 6, [diagnostics-by-origin.md](diagnostics-by-origin.md)).

- Any phase builds a diagnostic from origins only. THIR nodes, MIR
  instructions and MIR slots carry origins. A MIR slot carries its name,
  written by lowering.
- The diagnostics crate turns origins into files, lines and columns with a
  `SourceMap` (owner to file and start offset) that the session gives it.
  This happens in **one place**, used by the terminal printer, the language
  server (UTF-16), the playground and the fixture runner.
- A diagnostic is stored with the result that found it: the checked
  declaration, the copy, or the MIR body. Gathering sorts by file and place and
  drops exact repeats.
- An error in a copy has its origin in the generic declaration, and a label at
  the use.
- Because origins are counted from the declaration, adding a line above a
  function keeps its diagnostics valid; only the source map changes.

Example: `flow` finds a use after a move. Today it is given the source file
and slices the variable's name out of it. Afterwards it reads the name from the
MIR slot, labels the slot's origin and the use's origin, and never sees a
file.

### 4.7 Editor

- In an editor session, `check` records facts for every declaration it
  checks: each name and what it refers to, and each literal's type. A
  command-line session records none.
- Hover, definition and completion keep their own check of the declaration
  under the cursor, on the text as typed: it takes 4.4 ms on the benchmark
  program ([editor-facts-kept.md](editor-facts-kept.md), 3.3).
- Unfinished code: the parser's holes stay, `check` checks what it can, and the
  facts for the rest are there.
- Find references, document highlight and rename scan the facts each kept
  result holds; no index is stored beside them. Rename refuses a name that
  could stand for something else where it is written, a change of export,
  and a place in another package.
- Semantic highlighting takes keywords, literals and comments from the lexer,
  and names from the facts: function, method, struct, interface, alias,
  built-in type, type parameter, constant, variable, parameter, field,
  module (`editor::name_classes`); a word the lexer reads as a keyword has
  none. The language server and the playground use the same data.

### 4.8 One protocol, two transports

The `lsp` crate becomes a message handler over a session, with no IO, plus a
stdio transport. The playground runs the same handler in a Web Worker through
a small wasm binding. Edits arrive as small changes with UTF-16 positions. A
run uses a separate instance, so a program stuck in a loop does not take the
editor down. A stack overflow kills an instance; the worker starts a new one
from the files it holds.

### 4.9 Tests

- `//~` marks stay: they say what is reported.
- A `<name>.stderr` beside each negative fixture holds the full printed
  diagnostics without color. `PEEPER_BLESS=1` rewrites it.
- A question line puts a `^` under a place on the nearest line above with
  code, and names the request. The answers, which can be many lines of
  Markdown, go in `<name>.editor` beside the fixture, which `PEEPER_BLESS=1`
  rewrites:

  ```peeper
  let b = boxes::Wrap(300);
  //             ^ hover
  //             ^ definition
  ```

- The runner checks every fixture through the command line and through the
  language-server handler, and requires the same diagnostics from both.

## 5. Steps

Each step deletes state or a decision, measures its rows of section 2, and
stops for review.

1. **Fixture runner.** Add `.stderr` snapshots for the 121 negative fixtures,
   editor marks for hover, definition and completion, and the CLI and
   language-server comparison. This replaces the hand-written editor tests the
   marks cover (`lsp/src/tests.rs`, 2049 lines; `editor/src/tests.rs`, 389).
   It protects every later step.
2. **Stable declaration ids** ([stable-declaration-ids.md](stable-declaration-ids.md)).
   Deletes the place in the reuse fingerprint, the kept-in-place and moved
   logic in `compile::run`, and the string paths in
   `SummaryKey::Declaration`.
3. **One type table** ([one-type-table.md](one-type-table.md)). Deletes
   `Table`, the parked tables, `use_table`, `reuse_table` and the `bring_in`
   functions; copies stay per module until step 7.
4. **Type facts from one walk** ([type-facts-from-one-walk.md](type-facts-from-one-walk.md)).
   Each kind gives its parts and its
   representation; the walks replace the per-kind recursion. Measured by
   adding a probe type kind and counting the places it must be handled.
5. **The session owns scheduling and results** ([session-owns-scheduling.md](session-owns-scheduling.md)). Deletes the checker fields
   listed in section 4, and `check`'s dependencies on `lower`, `flow` and
   `eval`.
6. **Diagnostics by origin, and a `mir` crate** ([diagnostics-by-origin.md](diagnostics-by-origin.md)). Deletes the source files in
   `flow` and slicing names out of the source. `flow`, `eval` and `llvm` depend
   on `mir` alone.
7. **Reuse per declaration** ([reuse-per-declaration.md](reuse-per-declaration.md); done). Deletes module-level reuse. A reused
   result's places move with its declaration, so a comment between
   declarations checks nothing again. A generic copy becomes a
   result of its own, with its reads and errors, made once and shared, which
   deletes the per-module copies. A body's results are kept with it, so a
   reused function is not checked again for a run, which deletes the rule
   that a reused module's findings are kept whole
   (`Checker::report_from_body`).
8. **Editor facts kept** ([editor-facts-kept.md](editor-facts-kept.md); done). A
   reusable session keeps each result's facts. Adds find references,
   document highlight, rename and semantic highlighting, each with fixture
   marks; hover, definition and completion keep their own check of the
   declaration at the cursor, which is cheap.
9. **One handler for the language server and the playground** ([one-handler.md](one-handler.md); done). Deletes the
   playground's JSON protocol.

## 6. Evidence from other compilers

- Query-based compilers (rustc's query system, rust-analyzer's salsa) compute
  results on demand by key, and reuse a result while what it read is
  unchanged. The session does the same with a small table per kind of
  result, not a framework.
- Zig keeps every type and value in one intern pool for the whole
  compilation, and records dependencies per declaration for incremental
  builds.
- Hopper (`../peeper-next`) has one type table (`type_table.rs`), stable
  declaration ids (`names/src/lib.rs`), reuse per body with recorded lookups
  including failed ones, positions counted from the body, and one language
  server handler for native and browser (`host/src/wasm.rs`). This design does
  not take its typed MIR or its hand-written invalidation
  (`Session::set_file`).

## 7. Open questions

1. A copy's errors: shown once at the first use in program order (proposed),
   or at every use?
2. Type-table growth in long editor sessions: measure first, rebuild only if
   needed (proposed)?
3. The editor mark syntax in section 4.9.
4. Rename coverage: a background check of the whole workspace (proposed), or
   checking files on demand when rename is asked?

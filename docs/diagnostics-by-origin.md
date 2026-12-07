# Design page: diagnostics by origin, and a `mir` crate

Status: **approved 2026-12-07; built the same day (section 9).** Step 6 of
[target-architecture.md](target-architecture.md).

## 1. The problem

The phases after lowering read source files, and they can see checked types.

- **`flow` is given the source file.** 19 parameters pass it (the target
  page counted 18). They run from each entry point
  (`report_variable_state_errors`, `flow/src/variable_state.rs:45`;
  `report_missing_return`, `missing_return.rs:29`; `warn_unreachable_code`,
  `unreachable.rs:20`; `report_loan_errors`, `loans/mod.rs:197`) down to each
  message builder (`loans/errors.rs:37`, `:114`, `:169`, `:232`). Bodies whose
  loan checks wait for each other get a function for it, `file_of`
  (`loans/mod.rs:223`). `flow` needs the file because a label holds its file
  (`Label::file`, `diagnostics/src/lib.rs:111`; `Fix::file`, `fix.rs:17`).
- **Names are read out of the source after the checker.** `flow` slices a
  variable's name from its slot's span (`variable_state.rs:301`, `:327`,
  `:408`; `loans/errors.rs:99`). The LLVM writer slices the name a debugger
  shows (`llvm/src/body.rs:431`), and the MIR dump the slot names it prints
  (`model/src/mir.rs:1395`). The cause: no name is stored anywhere. An
  identifier is its span (`Ident`, `tree/src/ast.rs:192`). A THIR variable
  (`thir.rs:122`) and a MIR slot (`mir.rs:140`) keep only a span, and a
  `hidden` flag that says the span is not a name (`thir.rs:139`,
  `mir.rs:155`).
- **One help quotes written code, not a name.** A part moved out of the value
  that holds it gets "lend it again with `&mut h.shape.*`"
  (`variable_state.rs:380`). The text `h.shape` is sliced from the source. No
  name in MIR can give it.
- **A MIR body does not say whose text its spans are in.** So that fact
  travels beside the body: `flow`'s `file`, the LLVM writer's per-function
  `file` ("which a copy's module may not be", `llvm/src/body.rs:383`, `:54`),
  and the MIR dump's `file` (`mir.rs:1069`).
- **`flow`, `eval` and `llvm` depend on `model`**, which holds THIR and the
  checked types (`model/src/lib.rs:1`). They use only the MIR, the ids every
  phase shares (`model/src/lib.rs:18-72`), the target machine (`eval`,
  `llvm`) and constant values (`eval`). Nothing stops them from reading a
  checked type. `toolchain` depends on `model` only to name a target
  (`tools/toolchain/src/main.rs:20`).

## 2. What stays true

- Every diagnostic's message, places, notes and order, except the one help of
  section 3.4.
- The MIR and THIR dumps, debug info and panic messages.
- The CLI, the language server and the playground show the same diagnostics.
- Each phase keeps its own node types. Nothing of THIR or the checked types
  moves to `mir`.

## 3. The design

### 3.1 Crates

```text
ids      ModuleId, DefId, ConstArguments, DeclarationCopy           from model/src/lib.rs
machine  Machine, Os                                                from model/src/machine.rs
source   Span, SourceFile, and now Origin, Owner, SourceMap         depends on ids
mir      the MIR, and constant values                               from model/src/mir.rs, constant.rs
model    THIR, semantic types, layout, program, entries,            depends on mir
         editor facts, arithmetic
```

`flow`, `eval` and `llvm` depend on `mir`, `ids`, `machine` and the base
crates, not on `model`. `model` depends on `mir`, as its parts already do: a
conversion gives a MIR cast (`semantic_types/conversions.rs:65`), and a
layout gives a MIR class (`layout.rs:7`).

- **The ids get their own crate.** `source` needs `DefId` for an origin
  (section 3.3), and `mir` needs `DeclarationCopy` for a call. Neither may
  depend on `model`. `ConstArguments` gets `from_index` and `index`, as
  `ModuleId` has, since `Types` can no longer reach its field. THIR's `Callee`
  stays in `model`: MIR has its own (`model/src/mir.rs:767`).
- **The machine gets its own crate.** `toolchain` and the drivers name a
  target with no IR.
- **Constant values go to `mir`.** They are what a run takes and gives
  (`model/src/constant.rs:1`), and `eval` sees only `mir`.

### 3.2 Names

```text
thir::Variable  name: Option<Box<str>>   replaces hidden; None for one the checker made for a value
mir::Slot       name: Option<Box<str>>   replaces hidden; copied by lowering
```

The checker writes the name where it declares a variable
(`check/src/statement.rs:191`, `:356`, `:538`; `base/locals.rs:51`;
`statement/loops.rs:44`). Lowering copies it into the slot
(`lower/src/lib.rs:133`, `:283`). The temporary lowering makes at `:609` has
none. `flow`'s messages, the LLVM writer's `DILocalVariable` and both dumps
read it. The dumps lose their `file` parameter (`mir.rs:1069`,
`thir.rs:573`).

### 3.3 Origins

```text
Origin     { owner: Owner, span: Span }
Owner      File(Arc<SourceFile>) | Declaration(DefId)
Label      { at: Origin, message }
Fix        { at: Origin, new_text }
SourceMap  the program's files by module id; locate(origin) gives the file and the span in it
```

- **`Declaration(def)`**: the span is in the text of the declaration `def`.
  Until step 7 it is an offset in its module's file. Step 7 counts it from
  the declaration's start; of the places that read origins, only `locate`
  changes.
- **`File(file)`**: a label made while loading, and the checker's own labels
  until step 7. Loading parses every file before modules get ids
  (`project/src/lib.rs:449`), so a parse error cannot name a module; its file
  is its owner. The target page's `File(FileId)` changes to this.
- **`Diagnostic::label`** takes an owner (`impl Into<Owner>`: a file or a
  declaration), a span and a message.
- **`mir::Body.declaration: DefId`** says whose text the body's spans are in:
  a function's own, a copy's generic, or for a run, the declaration the
  expression is written in. Lowering writes it. `flow` labels with it, and
  loses every `file` parameter and `file_of`. The LLVM writer finds a
  function's file with it, and loses its per-function `file`.
- **One place finds a file.** Everything that reads a label's or a fix's file
  reads it through `SourceMap::locate`:
  - the terminal printer (`printer.rs`, `printer/layout.rs`);
  - `peeper fix` (`fix.rs`);
  - the language server (`lsp/src/convert.rs`, `server/sync.rs:205`);
  - the playground (`browser/src/main.rs:275`);
  - the loader's list of files with errors (`project/src/lib.rs:321`);
  - `Diagnostic::reports_same` (`lib.rs:220`).

  So do the places that turn a span into a line: debug info and panic text in
  the LLVM writer, and the interpreter's panic text
  (`compile/src/lib.rs:158`). `Program` makes the source map from its
  modules.
- **A run's failure** (`Failure::Stopped { function, span }`) gets the label
  `Declaration(function.definition)`. This replaces the lookup of the
  function's file (`check/src/functions/bodies.rs:166`).

### 3.4 The help that quotes code

The help for a part moved out of its holder becomes two guesses with fixes,
built from origins:

- `&mut ` before the place, and the step (`Moved::lent_again`: `.*` or
  `[..]`) after it;
- `&` before the place, and the step after it.

The printer draws each fixed line, as it does for "did you mean". An editor
offers both as quick fixes. `peeper fix` applies neither, as for every guess.

Today (`test_programs/interfaces/negative_interface_reference_move.stderr`):

```text
   = help: lend it again with `&mut h.shape.*`, or `&h.shape.*` to only read
```

After, in this shape:

```text
   = help: lend it again with `&mut`
   |
17 |     let s: &mut Shape = &mut h.shape.*;
   |
   = help: or with `&`, to only read
   |
17 |     let s: &mut Shape = &h.shape.*;
```

Three fixtures' snapshots change (5 helps), and four `//~ help:` marks in
two of them.

## 4. What this deletes

- `flow`'s 19 `file` parameters, `file_of`, and its `SourceFile` imports
  (5 files).
- Every slice of source text after the checker: 7.
- The `hidden` flags of THIR variables and MIR slots.
- The LLVM writer's per-function file, and the dumps' `file` parameters.
- From `model`: the MIR, the machine, constant values and the shared ids
  (moved). `flow`, `eval`, `llvm` and `toolchain` no longer depend on it.

## 5. Hard cases

- **A copy's error.** Its body's declaration is the generic, so its labels
  point into the generic's text. The checker adds the label at the use
  (`report_from_copy`), as now.
- **Loan checks that wait for each other.** Each body labels with its own
  declaration. Nothing maps a copy to a file.
- **A run that stops in another module's function.** The label names that
  function's declaration, and the printer finds its file.
- **A reused module.** Its kept findings name declarations by `DefId`, which
  stays the same through a session (step 2). A module keeps its findings only
  when its text is unchanged (`compile/src/lib.rs:192`), so `locate` finds
  the same place.
- **A file that is not a module's.** The editor parses part of a file for
  completion (`editor/src/completion.rs:371`). Its labels own their file, as
  now.
- **A copy the LLVM writer writes into another module.** Its body's
  declaration is the generic, so its debug lines and panic places come from
  the generic's file, as the per-function `file` gave them.

## 6. Measures

| | Before | Target |
| --- | --- | --- |
| Crates after lowering that depend on `model` (`flow`, `eval`, `llvm`) | 3 | 0 |
| Crates that depend on `model` | 12 | 8 |
| `flow` parameters that pass a source file | 19 | 0 |
| Places after the checker that read a name or code out of a source file | 7 (`flow` 5, `llvm` 1, the MIR dump 1) | 0 |
| Flags that say a span is not a name | 2 | 0 |

## 7. How it is checked

- Every fixture passes without blessing, except the three of section 3.4.
  Their new snapshots are read line by line.
- The MIR and THIR dumps are unchanged. So is the LLVM text of a debug build
  of a few fixtures with locals, a copy and a panic.
- `flow`, `eval` and `llvm` build with `model` gone from their `Cargo.toml`.
  No `SourceFile` and no `.slice(` is left in `flow`, `eval`, `llvm` or `mir`.
- The language-server comparison over the fixtures passes.
- A printer test draws both fixed lines of the new help.
- The compile benchmark (`peeper/benches/compile.rs`) runs before and after
  part 2, which stores a name per variable.

## 8. Order

1. The `ids`, `machine` and `mir` crates: moves and respelled paths only.
2. Names: `name` replaces `hidden` in THIR and MIR. `flow`, the LLVM writer
   and the dumps read it.
3. Origins: `Origin`, `Owner`, `SourceMap` and `Body.declaration`. `flow` and
   the LLVM writer lose their files. The help of section 3.4 changes.

Each part keeps every test passing (part 3 with the three new snapshots) and
stops for review.

## 9. What was built

Three parts: the `ids`, `machine` and `mir` crates (`fed54ca4`); names
replacing `hidden` (`33d2f4d0`); origins.

| | Before | After |
| --- | --- | --- |
| Crates after lowering that depend on `model` | 3 | 0 |
| Crates that depend on `model` | 12 | 8 |
| `flow` parameters that pass a source file | 19 | 0 |
| Places after the checker that read a name or code out of a source file | 7 | 0 |
| Flags that say a span is not a name | 2 | 0 |
| Instructions of one compile of the benchmark (`scripts/bench-instructions.py`) | 4,435.7M | 4,481.3M (+1.0%: names +0.85%, origins +0.17%) |

Built as designed, with these differences:

- THIR's `Callee` stays in `model`: MIR has its own (section 3.1).
- `Owner` compares itself: a file by its path, a declaration by its id. The
  checker's cycle report and `Diagnostic::reports_same` both ask it.
- `SourceMap` has `locate_in_declaration`, which `locate` uses for a
  declaration and the LLVM writer calls for its body's spans, so finding a
  debug line clones no file, and `files`, which names each module's compile
  unit.
- A variable-state error names a declared variable; a nameless slot there
  panics as a compiler bug (`written_name`, `flow/src/variable_state.rs`).
- The grep check "MIR readers read only MIR" in `scripts/check.sh` is
  deleted: Cargo checks it now.
- The printer test of the new help is the three fixtures' snapshots, which
  draw both fixed lines.


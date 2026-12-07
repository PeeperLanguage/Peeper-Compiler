# Design page: reuse per declaration

Status: **approved 2026-12-07; 3.1 revised the same day (spans stay file offsets).** Step 7 of
[target-architecture.md](target-architecture.md).

## 1. The problem

A compile reuses whole modules, so one edit checks a whole module again, and
generic copies are made once per module that uses them.

- **The unit of reuse is the module.** `Checker::reuse`
  (`check/src/base/summary.rs:106`) takes a module's checks from the compile
  before only when its text is the same (`:110`) and what it read of other
  modules still holds. Otherwise `compile_module`
  (`compile/src/lib.rs:361`) checks every declaration of it again (`:371`).
  `a_body_edit_checks_only_its_module` (`compile/src/tests.rs:867`) states
  it: editing one body checks the whole module.
- **A comment is an edit.** Adding a line anywhere in a module changes its
  text, so every declaration in it is checked again, and every span after the
  line moves. Spans are offsets in the file: THIR, MIR, editor facts and the
  checker's labels all hold them (`Checker::error`,
  `check/src/base/reporting.rs:91`).
- **A module records only what it reads of other modules.** `Checker::read`
  skips its own module (`summary.rs:61`, `:69`), since it is checked again
  whole. Results are kept per module (`ModuleChecks`, `check/src/lib.rs:130`),
  diagnostics included (`Checker::report`, `reporting.rs:82`).
- **Each module makes its own copies.** `TableWork::copies`
  (`check/src/lib.rs:104`) and `copies_to_build` are per checking module, so
  `left` and `right` in `test_programs/modules/run_generics_across_modules`
  each build `Wrap<i32>`. A copy's findings carry where to report them
  (`Copied::used_in`, `reported_in`, `generics/copies.rs:41`), and a module's
  check hashes the whole text of every generic it reads (`summary.rs:247`),
  because it builds copies from that text.
- **A reused function is checked again for a run.** Bodies are not kept with
  results, so a reused module's function is checked again when a constant
  runs it, and `Checker::report_from_body` (`functions/bodies.rs:56`) drops
  what that check finds again.

## 2. What stays true

- Every diagnostic, its places and its order; every fixture passes without
  blessing.
- A compile after an edit gives what a fresh compile gives
  (`an_edit_reuses_only_what_a_fresh_compile_agrees_with`,
  `compile/src/tests.rs:2190`, and the other reuse tests).
- Checking order, cycles, the copy limits of 64 and 256, and const
  evaluation behave as now.

## 3. The design

### 3.1 Positions follow their declaration

Spans stay offsets in the file, one meaning everywhere. What moves is found
in one place, the source map:

- **A place inside a declaration is owned by it.** Each checker label names
  its owner where it is made: the declaration being checked
  (`Checker::current_declaration`, the innermost frame), or the declaration
  it points into, which the site knows (a cycle's step, a copy's use,
  `Copied::used_by`). Nothing works the owner out again from an offset. A
  place outside any declaration (an import) keeps `Owner::File`. Flow and the LLVM writer already locate MIR through
  the body's declaration (step 6).
- **A kept result remembers where its declaration started** when it was
  checked. The source map holds each declaration's shift since then, and
  `locate_in_declaration` adds it. In a fresh compile every shift is 0; after
  a comment above a function, its kept diagnostics, facts and debug lines
  move with it.

Counting bytes from the declaration start was rejected: inside the checker a
tree span and a THIR span would both be `Span` with two meanings. Hopper
(`../peeper-next`) keeps token indices counted in each body and finds a
place through the body's current tokens (`check/src/body.rs:105`,
`compiler/src/lib.rs:552`), so even a comment inside a body changes nothing;
that needs token positions in every phase's storage, a step of its own if a
comment inside a body ever matters. Here such a comment checks that one
declaration again.

### 3.2 A result per declaration, with its reads

```text
DeclarationResult { text: u64, start: u32, reads: [(Read, u64)], checked, diagnostics, body }
Read  Name(owner, name) | Names(owner) | Declaration(DefId) | Loans(DefId) | Body(DefId)
```

- `text` hashes the declaration's own text, so a comment outside it, or a
  line added above it, changes nothing.
- `reads` records each lookup and each declaration it read, in its own module
  too, with the fingerprint it found. `Declaration(def)` is the face others
  see: its type or signature, a constant's value, a function's loans. A
  generic's face no longer includes its text (3.3). `Body(def)` is a function
  whose body a run used; its fingerprint is the body's text.
- `checked` is the type, signature or constant; `body` the function's checked
  findings and its MIR, kept so a run of a reused function needs no new check
  (3.4). Editor facts are not kept between compiles; keeping them is
  step 8.

A result is reused when its text and every read's fingerprint are the same.
The session keeps results by `DefId` in `Results`; `ModuleChecks` and
`Checker::reuse` go. A declaration is checked again only when it changed or
something it read did; its readers follow when its face changed.

#### Plan for part 2

**What is kept moves from the module to the declaration.** Reuse happens
only in a session that keeps `Results` (the editor, the tests); a CLI build
starts fresh.

| Kept per module today | In part 2 |
| --- | --- |
| `ModuleChecks::file` (`check/src/lib.rs:132`), compared whole (`summary.rs:110`) | each result's `text`: the hash of its declaration's own text, and `start`, where it began |
| `found`: each slot's type or constant (`base/found.rs:20`) | each result's `checked` |
| `reads`, by module path, of other modules only (`lib.rs:144`) | each result's `reads`, of every module, its own too |
| `summary`, the fingerprints others read (`summary.rs:179`) | deleted: a read's fingerprint is worked out when asked, a name from the current scope, a declaration's face from its current result |
| `const_body_dependencies`, module paths (`lib.rs:140`) | `Body(def)` reads |
| `diagnostics` (`lib.rs:146`) | each result's; a copy's findings stay with the declaration that used it until part 3 |
| `ModuleResults::loan_summaries` (`compile/src/lib.rs:100`) | each function's result |
| `reused` | each result's, until part 4 removes its last reader |
| `resolution`: the module's imports | stays: a changed import list drops the kept table, as `resolution_changed` does now (`compile/src/lib.rs:228`) |
| `TableWork` (copies, conformance) | stays per module until part 3; `read_types` becomes each result's |

**Reads that are missing today.** Every read goes through
`Checker::read` (`summary.rs:85`), which files it under the module being
checked. `read_declaration`, `read_name` and `read_names` skip that module
(`summary.rs:61`, `:69`), and so does `read_types` (`found.rs:203`),
because the module was checked again whole. Lookups of the module's own
names go through `name_in(self.current_module(), …)` (`scope.rs:62`,
`:118`). Part 2 drops the skips and files each read, and each finding, under the
result the work belongs to, which a frame records when it is pushed: a
declaration's own check belongs to it, so one checked on demand inside
another records its own reads and the asker records `Declaration` of it
(`check_once`, `found.rs:143`); a copy's check belongs to the result of
the frame that asked for the copy, since copies are made per use until
part 3. A label still names the frame's `definition`, whose text it is
in.

**Two results for a function.** Its signature is one result
(`check_once`, `found.rs:135`), like a type or a constant; its body is
another (`check_function_body`, then lowering and flow in the session).
`Tables::checking`, the module whose work is running (`lib.rs:51`),
becomes the result being built: a declaration, and for a function whether
its signature or its body. `check_once` already switches it for a
declaration checked on demand (`found.rs:155`); a copy does not switch it.

**Two faces.** `Declaration(def)` is a declaration's signature, type or
value. `Loans(def)` is a function's loan summary, read only by callers'
bodies, whose flow findings depend on it. Today `fingerprint` hashes the
loans into the one face every reader sees (`summary.rs:255`).

**Deciding reuse.** A result is reused when its declaration's text hash is
the same and every read gives the fingerprint it gave. A read first
settles the result it names: reused or checked again, which gives its
face. Signatures, types and constants form no cycles that are kept (a
cycle is an error, and a result with an error is checked again). Bodies
that call each other read each other's `Loans`; they are settled as a
group, reused when every member's text and every read leaving the group
are the same: the group the session already finishes together
(`report_waiting_loan_errors`).

**The shift.** A result records `start`. `Results::source_map(program)`
gives each reused declaration's shift (its start now less its recorded
start), and the drivers ask it instead of `Program::source_map`; a fresh
compile's shifts are 0.

**Tests.** `checked_modules` (`compile/src/tests.rs:813`) lists checked
modules, and 37 asserts compare such lists; they list declarations
instead. New tests: a body edit checks one declaration; a comment between
declarations checks none; a comment inside a body checks that one; a
moved declaration's error is shown at its new line.

**Pieces, each with every test passing:**
1. Reads and results per declaration, and reuse decided per declaration;
   module reuse and the module summary deleted. Reads are not recorded
   ahead of this: a field with no reader yet is not added. Measured before
   and after: instructions and memory.
2. The shift in the source map.

### 3.3 A copy is a result of its own

A copy is keyed by its `DeclarationCopy`, made once for the program, and
kept like a declaration: its reads are the generic's text and what its
arguments' types give. Its own findings belong to it, shown once, labeled at
its first use in program order (target page, open question 1), picked when
reports are gathered. `TableWork::copies`, `copies_to_build` and
`roots_too_deep` move to the session, once; `Copied::used_in` and
`reported_in` go, and so does hashing a generic's text into its readers.

### 3.4 Bodies kept with their results

A function's result keeps its MIR (the session's `Arc`). A run of a reused
function uses it, so nothing is checked twice, and
`Checker::report_from_body`'s rule for reused modules goes. Debug types are
kept by type with the fingerprint of the type they describe, so an edited
struct, which keeps its `TypeId`, gets new ones (the reason MIR was not kept
in step 5).

## 4. What this deletes

- `Checker::reuse`, `ModuleChecks` and the per-module summary.
- The per-module copy tables, `Copied::used_in` and `reported_in`, and
  hashing a generic's text into its readers.
- The rule in `Checker::report_from_body`.
- The fixture `run_generics_across_modules` stays as a test of one copy.

## 5. Hard cases

- **A type that needs a function's result** (target page, 4.3). `Width`
  records `Body(twice)`; editing `twice`'s body checks `Width` again, then
  `Row`, then its readers. A comment in `twice` changes nothing.
- **Cycles.** `const A = B; const B = A` is found on the session's stack, as
  now; neither result is kept.
- **A name that appears.** A declaration that looked up `x` and found
  nothing recorded `Name(module, x)` as `None`; declaring `x` changes it.
- **A declaration removed or renamed.** Its id is never reused (step 2);
  readers that read it find no fingerprint and are checked again.
- **Two declarations of one name.** Both keep their slots (step 2); the
  error is the module's, `Owner::File`, found when names are gathered.
- **A copy's errors and the use that shows them.** The first use in program
  order can change with an edit elsewhere; the label is picked at gathering,
  so the copy's result does not change.
- **A struct edited in place.** Its `TypeId` stays; its face changes, so its
  readers are checked again and their MIR and debug types are made again.

## 6. Measures

| | Before | Target |
| --- | --- | --- |
| Declarations checked again after editing one function body | every one in its module | that one, and those whose reads changed |
| Declarations checked again after adding a comment between declarations | every one in its module | 0 |
| … inside a function body | every one in its module | that one |
| Copies of `Wrap<i32>` in `run_generics_across_modules` | 2 (`left`, `right`) | 1 |
| Rules about which check reports | 1 (`report_from_body`) | 0 |

Measured with compile tests that count checked declarations, not modules.

## 7. How it is checked

- Every fixture passes without blessing.
- The reuse tests in `compile/src/tests.rs` count declarations instead of
  modules; new ones: a body edit checks one declaration, a comment checks
  none, a moved declaration keeps its diagnostics at the right line, a copy
  is made once and reports once.
- `an_edit_reuses_only_what_a_fresh_compile_agrees_with` stays, and the
  language-server comparison over the fixtures.
- The compile benchmark before and after each part: recording reads per
  declaration costs time and memory.

## 8. Order

1. **Places owned by their declaration.** Every checker label inside a
   declaration is owned by it; the output stays the same.
2. **A result per declaration, with its reads**, and the shift in the
   source map. Deletes module reuse.
3. **Copies as results of their own.** One copy per program.
4. **Bodies kept with their results.** Deletes the reused-module rule.

Each part keeps every test passing and stops for review.

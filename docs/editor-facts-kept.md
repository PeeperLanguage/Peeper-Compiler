# Design page: editor facts kept, and references

Status: **approved 2026-12-08; 3.3 revised the same day: a hover is cheap
(4.4 ms), so the requests at the cursor keep their own check.** Step 8 of
[target-architecture.md](target-architecture.md).

## 1. The problem

Each editor request checks again what the last compile already checked,
and throws away what it found, so nothing can answer a question about the
whole program.

- **A fresh checker per request.** `editor::hover`, `definition` and
  `completion` (`editor/src/lib.rs:43`, `:70`, `:128`) each call
  `Found::check` (`:198`), which makes a new type table, a new session and
  a new checker, checks the declaration at the cursor, and what it asks
  for on the way, and keeps its facts for that one answer.
- **Facts name the request's own table.** A fact holds `TypeId`s
  (`FactKind::Literal`, `PathType`, `Copy`, `Parameter`,
  `model/src/editor_facts.rs`) of the table `Found::check` made, and a
  local's (`Symbol::Local`) points into the THIR body it checked.
- **No question about the whole program.** Finding every use of a name,
  renaming it, or coloring each name by what it stands for needs the facts
  of every declaration; there is none to read, so there is no find
  references, rename, document highlight or semantic highlighting.

## 2. What stays true

- Every hover, definition and completion answer in the fixtures
  (`^ hover`, `^ definition`, `^ completion`) and the language server's
  tests.
- A compile no other follows records no facts (`Tables::new`'s
  `for_editor`), as it records no reads.

## 3. The design

### 3.1 Facts are kept with their results

A reusable session (`compile::Results::reusable`) records facts, and each
result keeps the facts its check recorded, as it keeps its findings
(step 7): a function's body result keeps its signature's and its body's, a
type's, constant's or signature's result its own. A reused result's facts
come back with it, their places moved with their declaration (`Owner`,
step 7, 3.1). Facts name `TypeId`s of the compile's table, which the
results keep.

### 3.2 No table of locals

A local's declaration is a fact of its own (`declare` records it, as each
use), so a local's references are the facts of its function that name it;
a table of locals beside them would store what they hold. Hover and
definition, which read a local's type, keep their own check (3.3). A
local is its function's: a parameter's fact is the signature's result's,
and names the body's local.

### 3.3 What reads the kept facts

**Hover, definition and completion keep their own check** of the
declaration at the cursor (`Found::check`). It is cheap: a hover inside the
last function of a benchmark-sized program (10 modules of 2,000 functions)
takes 4.4 ms in a release build. It reads the program as loaded for the
request, newer than the last compile, which runs once typing pauses
(`DEBOUNCE`); and completion needs the checked body at the cursor (the
expression before a `.`, the locals in scope) and the checker's names.

**References, document highlight, rename and semantic tokens read the kept
facts:** they need every declaration's, which a check of one does not
give, and a check of all would be a compile per request. The playground,
which keeps no results until step 9, compiles the program as a reusable
session for the request and reads the same way.

### 3.4 References, without a stored index

The uses of a declaration, a member (`owner`, `place`) or a local are the
kept facts that name it, plus its declared name. They are found by
scanning the program's kept facts; an index kept between compiles would
store what the facts already hold (`RULES.md`, 5.1). An index is added
only if the scan measures too slow on the benchmark program.

- **Find references:** every use, in every module.
- **Document highlight:** the uses in the file asked about.
- **Rename:** every use and the declaration, as one workspace edit. It is
  refused when the new name is not one identifier (the lexer decides);
  when it is written as a name already where the rename reaches (a
  local's function; a declaration's module and each function using it; a
  member's or a type's function's: its type's fields and functions), so it could stand for something else; when it
  changes whether a declaration another module uses is exported (its
  first letter's case); or when a place is in a module of another
  package than the project's, as a bundled library's are (a lone file is
  in no package, and is the project's). The package, not a folder,
  decides, so the playground, whose files are on no disk, keeps the rule.
- **Semantic tokens:** each name fact and each declaration's own name, by
  what it stands for (`editor::name_classes`): a module, a type (struct,
  interface, enum, alias or built-in), a type parameter, a function or
  method, a field, a parameter, a variable or a constant. A parameter is
  a local its function's signature's facts name. Null while the file has
  a change no compile has seen; the server asks the editor to ask again
  after each compile (`workspace/semanticTokens/refresh`).

## 4. What this deletes

Nothing: it adds the whole-program features. The requests at the cursor
keep their check (3.3).

## 5. Hard cases

- **A request before the compile after an edit.** The kept facts are of
  the text the last compile saw; the language server compiles after each
  change (`DEBOUNCE`), and answers from the last compile until then, as
  it publishes its diagnostics. Completion, on the text as typed, keeps
  its own check.
- **A name used through an import alias, and a method through a type.**
  The fact names the declaration, so the use counts wherever it is
  written; rename edits the name, never the alias.
- **A generic's copy.** Copies record no facts (`Checker::record`); the
  generic's own check, its body's too (`check_body`, which every caller
  now records through), records its text's, once.
- **A name with no declaration** (a built-in type) has no references and
  cannot be renamed.

## 6. Measures

| | Before | Target |
| --- | --- | --- |
| Time of a hover on the benchmark program | 4.4 ms | unchanged |
| Memory of the kept facts, benchmark program, language server | measured first | stated |
| Find references, rename, document highlight, semantic tokens | none | each, with fixture marks |

## 7. How it is checked

- Every fixture's `^` questions answered as now.
- New marks: `^ references` (each use, by line), `^ highlight`,
  `^ rename <name>` (the edited lines, or why it is refused), and
  `^ tokens` (the semantic tokens of the line above).
- The language server's run over every fixture.

## 8. Order

1. **Facts kept with their results;** references and document highlight
   read them.
2. **Rename.**
3. **Semantic tokens.**

Each part keeps every test passing and stops for review.

## 9. Decided

1. Completion keeps a check of its own (3.3), on the text as typed; the
   other requests read kept facts.
2. Rename is refused when the new name would stand for something else
   where it is used, would change whether a declaration another module
   uses is exported, or would edit a file outside the project (3.4).

## 10. What was built

### Part 1 (facts kept; references and document highlight)

- `Checker::record` files each fact under the result being built
  (`Tables::building`), as findings are; a reusable compile records them,
  its one check of each body too, and each kept result holds its facts,
  moved with its declaration when reused (`Checker::reuse_result`).
- `editor::references` finds what the name at the cursor stands for (a
  declaration, a member, or a local of one function) and every kept fact
  naming it, a declaration's own name too; the language server answers
  `textDocument/references` and `textDocument/documentHighlight` from it.
- Fixture marks `^ references` and `^ highlight`
  (`editor/names_across_modules`); `references_follow_a_reused_declaration`
  checks that after an edit above a function, a reusing compile's
  references are where a fresh compile's are.

Measured on the benchmark program (10 modules of 2,000 functions; a
release build of the compile, wall time, median of three, and peak
memory):

| Compile | Time | Memory |
| --- | --- | --- |
| As the command line compiles: nothing kept | 528 ms | 190 MB |
| As the language server compiles, facts off: reads kept | 606 ms | 221 MB |
| As the language server compiles: reads and 440,007 facts kept | 688 ms | 238 MB |

Facts cost the language server's full compile 82 ms and 17 MB (about 40
bytes a fact); a compile after an edit reuses most results and records
facts only for what it checks again.

### Part 2 (rename)

- `editor::rename` checks the new name with the lexer, finds the places
  `references` gives (the two share `named_at` and `places_of`), and
  refuses by the four rules of 3.4; the language server turns the places
  into one workspace edit (`convert::workspace_edit`, as code actions do)
  or answers the refusal as a failed request.
- Fixture mark `^ rename <new name>` (`editor/rename`): a local, a
  function across modules and a field renamed; each refusal once.

### Part 3 (semantic tokens)

- `editor::name_classes` classes each name of a file, protocol-free; the
  language server encodes them (`convert::semantic_tokens`, a constant a
  `variable` with `readonly`) and refreshes the editor's after each
  compile when it can.
- Fixed on the way: a generic's own body check recorded no facts
  (`compile` passed `false`), so references, rename and tokens missed
  names in generic bodies; `check_body` lost its `records_facts`
  parameter, since its check is always the body's one. And a rename
  right after an edit used the old text's places: it is now refused until
  the compile has seen each file it edits (`is_editor_text`, the rule
  `modules_of` keeps).
- Fixture marks `^ tokens` (`editor/name_colors`), and
  `kept_fact_answers_wait_for_the_compile`.

### The playground

The browser checker (`crates/driver/browser`) answers `place.ask` of
`references` and `rename` (with `new_name`), and `tokens` of a file, each
from a compile that keeps its facts, as the language server reads them;
the website's playground editor asks for references, highlight and
rename. A request there takes about 9 ms in the wasm build on the home
page's example. Its colors from tokens wait for a choice of colors.


# Design page: the session owns scheduling and results

Status: **written 2026-12-06; the owner asked for it to be built straight
after. Revised the same day: the arithmetic stays in `eval` (section 3).
Built 2026-12-07 (section 9).** Step 5 of [target-architecture.md](target-architecture.md).

## 1. The problem

The checker runs the phases after it, decides their order, and keeps their
results.

- **It builds bodies through to flow.** `Checker::build_function`
  (`check/src/functions/bodies.rs:42`) checks a body, lowers it
  (`lower_function`, `:97`), runs three flow passes on it, then its loan
  check (`check_loans`, `:125`), and keeps each function's loan summary
  (`ModuleChecks::loan_summaries`, `check/src/lib.rs:122`;
  `Copied::loan_summary`, `generics/copies.rs:49`) and the bodies whose loan
  checks wait for each other (`TableWork::waiting_loan_checks`,
  `lib.rs:86`; `finish_loan_checks`, `bodies.rs:193`).
- **It runs constants.** `evaluate_constant` (`bodies.rs:212`) lowers the
  expression, runs flow on it, builds every function it may call
  (`prepare_const_callees`, `:350`), keeps their MIR
  (`TableWork::built_bodies`, `lib.rs:74`) and runs the interpreter.
- **It decides which build reports.** A body built for a run and built again
  for the compile reports once: `build_function`'s `first` (`bodies.rs:51`)
  drops what the second build finds. `built_bodies` is per checking module,
  so a function of one module run by another module's constant is built
  as a first build again. Measured with a probe: `lib` declares a function
  with unreachable code, `main` declares `const N: usize = lib::F();`, and
  the warning is reported **twice**.
- **It keeps lowering's debug types** (`Checker::debug_types`,
  `lib.rs:50`).
- **`check` depends on `lower`, `flow` and `eval`** (`check/Cargo.toml`).
  Besides the above, folding operators uses the interpreter's arithmetic
  and lowering's choice of operation (`check/src/fold/operators.rs:26-29`,
  `fold/conversions.rs:9-10`). The arithmetic is `eval`'s by the owner's
  decision (ir-design.md, 2026-10-26); the choice of operation is a fact
  about checked types, as layout is.

The 2026-12-03 attempt gave the checker function pointers for these phases,
but the checker still called them in its own order and kept their results.
That is what this step must not repeat.

## 2. What stays true

- A compile-time value is asked for in one place only: the body builder
  (`check/src/base/locals.rs:183`).
- A body's check gives its THIR; what is found in it is reported where it
  is today, a copy's at its use (`Checker::report_from_copy`).
- Copies stay per module until step 7 (one-type-table.md, section 9): each
  module makes, checks and builds the copies it uses.
- Reuse stays per module, by fingerprints (step 7 changes it).
- Every fixture's output stays the same, the dumps' order included.

## 3. The design

**The session** (`compile::Session`) owns every table of a compile and
decides the order. Its tables:

| Table | Today | Writer |
| --- | --- | --- |
| `check::Tables`: the type table, module checks, copies, the declaration stack, editor facts | `Checker`'s own fields | the checker |
| Built bodies: the MIR of each body built, and its THIR until the compile hands it on | `built_bodies`, a THIR built again | the session |
| Loan summaries, by function | `ModuleChecks::loan_summaries`, `Copied::loan_summary` | the session |
| Loan checks waiting for a callee | `TableWork::waiting_loan_checks` | the session |
| Debug types | `Checker::debug_types` | lowering, called by the session |

**The checker keeps nothing between calls.** `check::Checker` becomes a
short-lived view the session makes for each request: the program's modules,
`&mut check::Tables`, and `&mut dyn check::Demands`. Checker code reads its
tables as `self.tables.types` where it read `self.types` (about 380 lines).
This is the cost of the session owning the tables: while a run is going, the
session hands the same tables to a new checker for a callee's body, which
Rust allows only when the tables are borrowed apart from the session.

**`check::Demands`** is what a check asks of the session, defined in `check`:

```rust
pub trait Demands<'p> {
    /// The value of `expression` of `body`, run at compile time for
    /// `definition`: `None` when what stopped it is reported already.
    fn evaluate(
        &mut self,
        tables: &mut Tables<'p>,
        definition: DefId,
        body: &thir::Body,
        expression: Id<thir::Expr>,
        captures: &[Id<thir::Variable>],
        temporaries: &[Id<thir::Variable>],
    ) -> Result<Option<constant::Value>, interpreter::Failure>;

    /// What callers know of `function`'s loans, for the reuse fingerprint.
    fn loans_fingerprint(&self, function: DefId) -> u64;
}
```

The session's `evaluate` works out the constant's shape, lowers the
expression, runs flow on it, asks a checker for the body of each function
the run may call that is not built yet (`Checker::body_to_run`: `None` when
it is on the stack or a copy grew too deep), lowers and flow-checks each,
and runs the interpreter. The checker reports a failure as it does now
(`report_const_failure`), with the stack it holds.

**Each body is built once per compile.** The session keeps the MIR of every
body it builds (`Arc`, shared with the LLVM writer's threads), and the THIR
of a body built for a run until the compile reaches it and hands it on. The
compile reaches each function in declaration order, as now, so dumps keep
their order. A copy's key holds the module that makes it, until step 7.

**Folding**: the operation an operator is on a number type
(`binary_operation`) moves from `lower::arithmetic` to `model::arithmetic`,
beside `layout`: the checker and lowering read one owner. The arithmetic
itself stays `eval`'s (`eval::operations`, the owner's decision of
2026-10-26), and so does a run's failure (`eval::interpreter::Failure`).
`check` keeps a dependency on `eval` for those plain functions and that
type only: it runs nothing of `eval`'s and keeps none of its results.

**The compile's order**, in the session: for each module in the program's
order, reuse it or check its declarations; for each function, ask a checker
for its body, lower it, run flow and its loan check, and hand it on; then the
copies the module made; then the waiting loan checks. A body's findings go
through `Checker::report_found`, which puts a copy's at its use.

**Editors**: `editor` makes a session as `compile` does, so a hover on a
constant that calls a function runs it the same way. `interpret` reads the
session's bodies; its own map of them goes.

## 4. What this deletes

- From the checker: `TableWork::built_bodies` and `waiting_loan_checks`,
  `Checker::debug_types`, `ModuleChecks::loan_summaries`,
  `Copied::loan_summary`, `bodies::Built`, the `first` rule, and the
  checker's `build_function`, `lower_function`, `check_loans`,
  `callee_loans`, `record_loan_summary`, `finish_loan_checks`,
  `prepare_const_callees` and `constant_shape` (they move to the session,
  which decides what they decided).
- `check`'s dependencies on `lower` and `flow`; on `eval`, all but its
  arithmetic and its failure type.
- In `compile`: `interpret`'s own map of bodies, and a body built twice.

## 5. Hard cases

- **A type that needs a function's result** (target page, 4.3): `type Row =
  [Width]u8`. The checker's builder asks the session for `Width`'s value; the
  session lowers it, finds `twice` unbuilt, asks a checker for its body,
  lowers it, runs flow, runs the interpreter, and gives back 6.
- **A run that calls a function being checked**: `const N: usize = f();`
  inside `f`'s own body. The checker gives no body for `f` (it is on the
  stack); the run stops with `NoMir`; the checker reports the cycle, as now.
- **A nested run**: a body built for a run has its own compile-time demand.
  The session's checker asks the session again; each call reborrows the
  tables, so nothing is borrowed twice.
- **A function run before the compile reaches it**: built once, at the run;
  the compile hands it on from its kept THIR and MIR, with no second check.
- **Another module's function run by a constant**: already built by its own
  module; the run uses its MIR. The probe's warning is reported once.
- **A generic copy run at compile time**: built for the module that makes
  it, as now.
- **Loan checks that wait for each other** (mutual recursion): kept by the
  session, finished at the module's end, reported through the checker.
- **Reuse**: a reused module's loan summaries come back with its checks
  (`Results` keeps them), so a later module's calls into it see them.

## 6. Measures

| | Before | Target |
| --- | --- | --- |
| Crates `check` depends on among `lower`, `flow`, `eval` | 3 | 1 (`eval`'s arithmetic, folding): built |
| Fields of `Checker` and `TableWork` | 9 + 9 | `Tables` 7 + 7; the view 3: built |
| Methods of `Checker` | 122 | 115 |
| Rules about which build reports | 1 | 0; a reused module's findings are kept whole until step 7 |
| A warning of a function another module's constant runs | reported 2 times | 1 |
| Production lines | | +1287, -982 (about 400 each way respelled) |

## 7. How it is checked

- Every fixture passes without blessing, dumps and `.stderr` included.
- A compile test for the probe: the warning is reported once (fails today).
- The compile, editor, language-server and playground tests pass.
- `check` builds with `lower` and `flow` gone from its `Cargo.toml`, and
  names nothing of `eval` but `operations` and `interpreter::Failure`.

## 8. Order

1. `binary_operation` in `model`: folding no longer uses `lower`.
2. The session: `check::Tables` and the view, `check::Demands`, bodies built
   once, loan summaries and debug types in the session, `check` free of
   `lower` and `flow`.

Each part keeps every test passing and stops for review.

## 9. What was built

- **Part 1**: `binary_operation` in `model::arithmetic`.
- **Part 2**: `check::Tables`, the view `Checker<'s, 'p>` and
  `check::Demands`; `compile::session::Session` builds each body once
  (`hand_on` for the compile, `evaluate` for a run), keeps its MIR (`Arc`,
  shared with the LLVM writer) and a run's THIR until the compile hands it
  on. Bodies and loan summaries are kept by the module whose compile builds
  them (`builder`): a function's own, a copy's user, until step 7. A reused
  module's loan summaries come back from `Results` (`ModuleResults`).
- **Changed from section 3.**
  - `interpret` keeps its map of bodies, by function: the session's are by
    module, and the interpreter asks by function alone. It goes once copies
    are shared (step 7).
  - The loans' fingerprint is a `u64` (`loans_fingerprint`), not a hasher
    passed in.
  - `grew_too_deep`, `next_copy`, `is_checking`, `made_copy` and `checking`
    are on `Tables`, so the session asks them without a checker.
  - Five tests that ran a constant moved from `check` and `lower` to
    `compile`, where runs are; `check`'s and `lower`'s tests give a checker a
    `Demands` that runs nothing.
- **Found after, and fixed**: a reused module's function that a module
  checked again runs is checked again, as a module keeps no bodies between
  compiles, and what its body found was added again to the reused module's
  kept findings: after an edit of `main`, an editor showed `lib`'s warning
  twice (three times before this step). A reused module's findings are now
  kept whole (`Checker::report_from_body`; test
  `a_reused_function_run_by_an_edited_module_reports_once`). This is a rule
  of module reuse: step 7 keeps a body's results by declaration, so the
  function is not checked again, and the rule goes. Keeping the MIR in
  `Results` instead was rejected: an edited struct keeps its type id, so a
  kept table of debug types would describe its old fields.

# Design page: one type table

Status: **approved and built, 2026-12-06** (copies per module until step 7, section 9). Step 3 of
[target-architecture.md](target-architecture.md).

## 1. The problem

Each module is checked in a type table of its own (`check/src/base/tables.rs`,
549 lines). A table's numbers mean nothing in another, so a type that crosses
a module is rebuilt in the table in use by `bring_in`, a match with an arm for
every type kind (26), which follows fields, arguments and pointers and keeps
a `brought` cache per table. The checker swaps tables in and out
(`use_table`, 7 calls) whenever it asks about another module's declaration,
and keeps a parked table per module (`OwnTable::parked`) between compiles.

A generic copy is built in the table of the module whose body makes it, so
two modules that call `boxes::Wrap(300)` build `Wrap<i32>` twice. Measured
on `test_programs/modules/run_generics_across_modules` (`-dump mir`,
2026-12-06): **17 copies built, 12 different**; `Wrap<i32>` and
`Box::Get<i32>` three times each, `Box::Show<i32>` twice.

Every new type kind must add an arm to `bring_in`, so import code knows
every type.

## 2. What stays true

- A declared type's id is already its declaration, not its content: the
  table interns `Named { definition, arguments }`, and `define_struct` /
  `define_interface` fill the fields in under that id later. No code interns
  a struct's content (checked: no `intern(Type::Struct ...)`).
- Reuse already follows content. A module that reads a struct is checked
  again when the struct's fields change, including fields of structs it
  holds (measured with a probe: `P` grows, a module reading only `S { p: P }`
  is checked again, and matches a fresh compile).
- Ids of modules and declarations stay the same while an editor's loads
  follow each other (step 2), so a `TypeId` that names them stays valid.

## 3. The design

**One table per compile.** The checker has one `Types`, one set of debug
types and one `TableWork`. A compile that reuses an earlier one starts from
that compile's table, which `Results` carries; a fresh compile starts empty.
The table only grows while a session lasts (shortcut: measure, rebuild if it
matters, as for the declaration slots).

**Declared types are defined again in place.** When a module is checked
again, each of its type declarations defines its content again under the
same id: `define_struct` and `define_interface` accept a type already
defined. A reused module defines nothing; its types are as they were, and
nothing it reads changed (section 2).

**What a module keeps.** `ModuleChecks` keep, by slot, the type each
declaration declares and each constant's type and value, now in the one
table's ids. `OwnTable::parked`, the table kept per module, goes.

**The module being checked.** `Checker::table`, the module whose table is in
use, becomes the module whose check is running: its reads are recorded and
its copies' errors reported there, as now. It no longer swaps anything.

**Copies.** A copy is made once per compile, keyed by its declaration and
arguments (`TableWork::copies`, as now), by the first use in the program's
order, and its errors are reported into that module, as now. `TableWork` is
not kept between compiles, as now, so a module checked again makes the
copies it uses again; the copy's types are already in the table.

**After checking.** `CheckedFunction::types` and `debug_types` are the
compile's. The interpreter finds a body by its function alone, no longer by
the table it was built in.

## 4. What this deletes

`Table`, `OwnTable::parked`, `use_table`, `reuse_table`, `parked_types`,
`bring_in`, `bring_in_arguments`, `bring_in_value`, the `CheckResult` trait,
`TableWork::brought`, and the table swaps in `check_once`; the per-module
copies (5 of 17 in the fixture).

Correction to the target page: the repeat filter in `Results::diagnostics`
stays. Besides one copy made in two tables, it drops a copy's error that
repeats what the generic's own check reported, and a module checked again
remakes copies whose errors a reused module already holds.

## 5. Hard cases

- **Generics across modules** (`run_generics_across_modules`): `Wrap<i32>`
  is made once, by `left`, the first module in order that calls it; `right`
  finds it made.
- **A struct edited between compiles**: its module is checked again and
  defines it again under its id; every module that read it is checked again
  (section 2); the others never saw its fields.
- **Types that point to each other** (`Node { next: *Node }`, `Pair<i32>` and
  `Holder`): a pointer names its target's id before the target is defined,
  as now; `bring_in`'s special handling of pointers goes with it.
- **A removed declaration**: its type stays in the table, unused.
- **Editor requests**: each request's checker starts with a fresh table, as
  now (step 8 keeps facts instead).
- **Several projects in one editor**: each keeps its own `Results`, so its
  own table.

## 6. Measures

| | Before | Target |
| --- | --- | --- |
| Copies built in `run_generics_across_modules` | 17 (12 different) | 12 |
| `tables.rs` | 549 lines | the lists by slot and `check_once` |
| `bring_in` arms | 26 | 0 |
| Table swaps (`use_table` calls) | 7 | 0 |
| Fields the checker holds (`Checker`, `TableWork`) | 10 + 9 | 10 + 8 |

## 7. How it is checked

- Every fixture passes without blessing, and the dumps of
  `run_generics_across_modules` show each copy once.
- The compile and language-server reuse tests pass; a test edits a struct
  that another module holds by value and compares with a fresh compile.
- A test reuses a module across a compile in which another module redefines
  a struct the first never read.

## 8. Order

1. One table per compile: `Checker` keeps one `Types`, `TableWork` and
   debug types; `bring_in`, the parked tables and the swaps go; copies are
   made once.
2. The table kept between compiles in `Results`, and types defined again in
   place.

Each part keeps every test passing and stops for review.

## 9. What was built

- **One step, not two.** A reused module holds type ids of the compile
  before, so the table is kept between compiles from the start (section 8's
  two parts are one change).
- **Copies stay per module until step 7.** Each module's work (`TableWork`)
  is its own, as each table's was: a module makes the copies it uses,
  records what they read and reports what they find. One copy shared by
  modules would have to give each of them its reads and errors; step 7 makes
  a copy a result of its own, with its own reads and errors, and shares it
  then. The fixture still builds 17 copies; copies keep `linkonce_odr`.
- **`bring_in` had a second job, kept.** It recorded a read of each
  declaration in a type that one module took from another, through fields,
  arguments, signatures and pointers. `Checker::read_types` keeps that, by
  the walk over a type's parts and fields (`Types::reached`), once per
  module and type in a compile.
- **A copy is made again each compile.** `value_type_at` makes the copy of a
  declared type with arguments whatever its slot holds, so a copy an earlier
  compile left defined is checked against its declaration as it is now.
- **Types defined again.** A struct or interface is made a declared name
  again before its check (`Types::undefine`), as `define_struct` and
  `define_interface` take one; the struct-edit tests panic without it.
- **Interface method tables interned**, so a kept table does not grow with
  every compile.
- **The interpreter** finds a body by its function alone (`MirOf`), and
  `Frame` no longer names a table.

| | Before | After |
| --- | --- | --- |
| Copies built in `run_generics_across_modules` | 17 (12 different) | 17 (12 in step 7) |
| `tables.rs` | 549 lines | `found.rs`, 252 |
| `bring_in` arms | 26 | 0 |
| Table swaps (`use_table` calls) | 7 | 0 |
| Fields the checker holds (`Checker`, `TableWork`) | 10 + 9 | 10 + 9 (`brought` became `read_types`) |
| Methods of `Checker` (counted the same way at `HEAD`) | 128 | 123 |
| Production lines | | +397, -660 |

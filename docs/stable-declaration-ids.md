# Design page: stable declaration ids

Status: **approved and built, 2026-12-06.** Step 2 of
[target-architecture.md](target-architecture.md).

## 1. The problem

A `DefId` is `{ module, index }`: the module's place in the program's
order (`project::load`, the `ids` built from `order`) and the declaration's
place among its module's top-level declarations (`Tree::declaration`). Both
are positions, so an edit that moves something renumbers what comes after
it. A compile that reuses an earlier one's results has to survive that:

- The reuse fingerprint of a declaration hashes its place
  (`check/src/base/summary.rs`, `definition.index.hash`), because readers
  keep declarations by their places. A declaration added above another
  changes the other's fingerprint, and every module that reads it is
  checked again.
- A kept type table names modules by their places, so it is kept only
  while its module and every module before it keep their places
  (`compile::run`: `kept_in_place`, `moved`, `table_kept`; `Checker::reuse`
  resets the table otherwise).
- Reuse keys are strings so they outlive the numbering
  (`SummaryKey::Declaration("Point::Sum")`).

Measured on 2026-12-06 with a probe of `compile`'s `recompile` (removed
after the run). `lib` declares `Ten` and `Two`, `user` reads `lib::Two`,
`main` imports `user` and `side`:

| Edit | Modules checked again |
| --- | --- |
| A function added to `lib` above `Two` | `lib`, `user` |
| A comment added to `lib` | `lib` |
| `side` imports `lib`, which changes the module order | `side` |

`user` is checked again only because `Two` moved down. After this step it is
not. (The comment still checks all of `lib`: reuse per declaration is step 7.)

## 2. The design

Ids stay plain indexes into lists, as fast as today, but they keep their
meaning for a whole editor session.

**Modules.** A load gives each module path the `ModuleId` it had in the
previous program, and a new path the next free id. `Program::modules` is
indexed by `ModuleId`. The program's order, each module after those it
imports, becomes its own list, `Program::order`. A module this load no
longer reaches keeps its slot, holding the previous load's `Module` (its
parts are shared, not copied), and is not in `order`.

**Declarations.** A module's `Declarations` put each declaration in a
slot, its `DefId::index`, by its key: its declared path (`Point`,
`Point::Sum`) and, for a path declared twice, which one it is. A key keeps
one slot while loads follow each other: a new key takes the next free slot,
and a removed declaration leaves its slot empty but keeps its key, so one
written again takes it back. The same text therefore always gives the same
slots, which is what lets a module's results be reused by its text. Walks go
in source order (`in_order`), so an empty slot is never read; reading one is
a panic, not stale data. An `Entry`'s `declaration` is its tree node
(`Id<Decl>`), which replaces `Tree::declaration(index)`; the span it held
is read from the node.

**A fresh load numbers as today.** With no previous program, module ids
follow the program's order and slots follow the source, so the command
line, the dumps and every fixture see the same ids as now.

**Who assigns them.** Each loading worker gives its module's slots, reading
the previous program's module of the same path, which is immutable; the
coordinator gives module ids when it orders the modules. Nothing is shared
while workers run.

**Iterating.** Code that visits every module or declaration walks
`Program::order` or `Declarations::in_order`. Indexing by id is unchanged,
so the 79 places that read `modules[definition.module.index()]` stay as
they are. Walks that must skip a module this load did not reach use
`order`: the compile, its diagnostics, `Program::module_of` and the
editor's lookup of a file. Lists made per module id by the backends (objects,
dumps) stay by id: a module not reached has nothing to write, and a build
loads afresh anyway.

**Reuse.** A compile's `Results` hold checks by module id, `None` for a
module it did not reach, and the order it went in; its diagnostics follow
that order. The next compile takes a module's checks by its id. Results
whose ids are not this program's, as after a fresh load, reuse nothing,
as results kept across a change of import resolution reuse nothing
(`resolution_changed`). A module's reads are trusted only of modules this
compile has finished, by checking or reusing them: the compile goes in
the program's order, so those are the modules before it.

Rejected: an opaque session-wide `DefId(u32)` with a table from id to
module and place. Every declaration access would pay one more lookup, and
the 79 places that read `.module` would each need the table. Rejected too:
ids made of path strings, as Hopper's are, which clone and hash strings on
hot paths.

## 3. What this deletes

- Re-checking a module because a declaration it read moved in its file. The
  fingerprint still hashes the slot (`summary.rs`): a program loaded afresh
  numbers slots by the source, and results kept across such a load must not
  hold another declaration's slot. Within an editor's session the slot no
  longer moves, so the hash no longer changes.
- `Tree::declaration(index)`, which read a position as an id.
- In `compile::run`, the split into kept-in-place and moved modules; in
  `Checker::reuse`, the `table_kept` parameter and the table reset. A
  module's previous checks are found by its id, with its table.
- The string paths in `SummaryKey::Declaration`, which becomes a `DefId`,
  and the owner text of `SummaryKey::Name` and `Names` (`Point::`), which
  becomes a `scope::Owner`. The names themselves stay names: a lookup may
  find nothing, and a name that appears later must invalidate it. Two
  declarations of one path no longer share a key, so their fingerprints are
  no longer merged: a reader of the first is not checked again when a
  second is written.

Correction to the target page: `resolution_changed` stays. It discards
results when an import starts resolving to another module, which stable
ids do not change.

## 4. How it is checked

- The probe's edits, as a `compile` test: a declaration added above
  another checks only its own module.
- A test that removes a module and a declaration between compiles: nothing
  reports from the stale slots, and the next compile reuses what it can.
- Every fixture passes without blessing: a fresh load numbers as today.
- The language server's edit tests (`names_across_modules_after_edits`,
  `names_in_a_function_with_const_parameters_stay_after_edits`) pass.

## 5. Risks

- A walk over `modules` or a module's entries that forgets `order` would
  check a stale module or declaration. Each walk is moved in this step, and
  the removal test above covers it.
- Stale slots keep their trees until the session ends (shortcut: rebuild
  the ids when stale slots grow large, measured first; the type table of
  step 3 has the same policy).

## 6. Order

1. Declaration slots: `Module::order`, `Entry`'s syntax node, slots kept by
   key in the loader; the place leaves the fingerprint.
2. Module ids: `Program::order`, ids kept by path; the kept-in-place logic
   and `table_kept` go.
3. `SummaryKey::Declaration` by `DefId`.

Each part keeps every test passing and stops for review.

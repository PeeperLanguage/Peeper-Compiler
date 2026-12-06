# Design page: type facts from one walk

Status: **approved 2026-12-06; part 1 built.** Step 4 of
[target-architecture.md](target-architecture.md).

## 1. The problem

A type kind answers each question in its own match, and most of those matches
repeat one walk: go into the parts, combine their answers. Measured with a
probe (a `Type::Probe` kind added, the workspace built until it compiled, then
removed): **11 functions fail to compile** until they name the new kind,
681 lines in all.

| Function | Where | Lines | Own question or repeated walk |
| --- | --- | --- | --- |
| `parts` | `model/src/semantic_types.rs:955` | 35 | own: the types a kind is made of |
| `substitute` | `semantic_types.rs:716` | 96 | own: the kind built again from new parts |
| `borrows` | `semantic_types.rs:253` | 31 | own: whether a value is a loan |
| `is_copy` | `semantic_types.rs:657` | 26 | own: the copy rule |
| `write_real_text` | `semantic_types.rs:1174` | 108 | own: the text |
| `hash` | `semantic_types.rs:1039` | 89 | walk: feeds parts, declarations by path |
| `layout` | `model/src/layout.rs:26` | 49 | walk: size and alignment |
| `held` | `layout.rs:98` | 20 | walk: register, two words, memory or nothing |
| `holds_loans` | `semantic_types.rs:569` | 27 | walk: loans in fields and elements |
| `holders_in` | `semantic_types.rs:605` | 26 | walk: count of loans |
| `debug_type` | `lower/src/lib.rs:751` | 174 | walk, plus what DWARF needs of a kind |

Three more repeat the same walk behind a `_` arm, so a new kind compiles but
falls into a default: `add_holders` (`lower/src/lib.rs:712`),
`constant_shape` (`check/src/functions/bodies.rs:412`) and `field_placed`
(`layout.rs`). Each of `layout`, `held`, `field_placed`, `holders_in`,
`add_holders`, `constant_shape` and `debug_type` sorts the kinds into the same
few shapes: one register, two words, fields at offsets, a repeated element,
or no value.

**Correction to the target page.** It says a new combination costs a large
change, citing `aa320f3c` (31 files) and `32a8a225` (35 files). Most of those
files are fixtures, and most of the code is the loan rules in `flow` (+244
and +136 lines), which is real work. The per-kind code was small:
`aa320f3c` added 147 lines in `check`, `model`, `lower` and `llvm`. What a
new **kind** costs is the 11 functions above. The next kinds the language
expects are enums and `map[k]v`.

## 2. What stays true

- `parts` and `values` already give the walks for `could_be_same`,
  `find_parameters`, openness, the recursion in `substitute`, and
  `read_types` (step 3).
- A struct's offsets, size, alignment and loan count are worked out once,
  when it is defined (`StructInternals`).
- After step 3, a `TypeId` means one type for as long as results are reused.
  A compile keeps results only with the table they were made in
  (`compile::run`: a fresh table reuses nothing).

## 3. The design

**Each kind answers six questions about itself**, one match each, keeping
`#[deny(clippy::wildcard_enum_match_arm)]` so the compiler names every place a
new kind must answer:

1. `parts`: the types it is made of (as now).
2. `substitute`'s match: the kind built again from new parts (as now).
3. `representation` (new, `layout.rs`): how a value is laid out.
4. `borrows`: whether a value is a loan (as now).
5. `is_copy`: its copy rule (as now).
6. `write_real_text`: its text (as now).

```rust
pub enum Representation<'t> {
    /// One number: `bool`, integers, floats, `&cstr`, references, raw pointers.
    Register(Class),
    /// An address, then a second word: a slice and `&str` (a length), an
    /// interface reference and an owned interface (a method table).
    TwoWords { first: TypeId, second: TypeId },
    /// Fields at offsets: a struct (its kept internals) and a range.
    Record { fields: Cow<'t, [TypeId]>, offsets: Cow<'t, [u64]>, size: u64, align: u64 },
    /// `count` values of `element`, one after another: an array.
    Repeat { element: TypeId, count: u64 },
    /// No value: an error's type, `void`, a function's.
    Nothing,
}
```

**Walks over the representation** answer the rest, and name no kind:

- `layout`, `held` and `field_placed`;
- `holders_in` and `holds_loans`, whose leaf is a value's own loan: what
  `borrows` gives, or `Some(true)` for an owned interface (the `&mut` on the
  value it took), as their own arms say today;
- `add_holders` in `lower` and `constant_shape` in `check`;
- `debug_type` in `lower`. It still asks a kind for what DWARF wants of it
  alone: a scalar's encoding (`bool`, signed, unsigned, float) and a record's
  field names (a struct's from its declaration, a range's fixed names). Sizes,
  nesting and pointers come from the walk.

**`hash` goes.** A fingerprint feeds the `TypeId` itself. Step 3 keeps one
table while results are reused, so an id means the same type in both
compiles. A declared type's id is its declaration and arguments, and its
fields stay out of the hash, as now: a reader of its fields reads its
declaration (`read_types`). `Types::hash`, `hash_value` and the paths that
`summary.rs`'s `hash_type` feeds go with it.

## 4. What this deletes

- `Types::hash`, `Types::hash_value` and the declaration closure in
  `summary.rs` (about 110 lines). One of the 11.
- The per-kind arms of `layout`, `held`, `holds_loans` and `holders_in`.
  Four of the 11 become walks.
- The kind arms of `field_placed`, `add_holders` and `constant_shape`, and
  the layout half of `debug_type`.

## 5. Hard cases

- **An array of structs holding slices**:
  `Repeat { Record { .., TwoWords } }`. Layout, holders, constant shape and
  debug info all come from the one walk. No code names the pair.
- **An owned interface**: `TwoWords` (address, table), and it holds a `&mut`
  loan though it does not borrow (`borrows` is `None`, as now).
- **A range**: a `Record` of `range_fields`, offsets worked out by
  `struct_layout` as now (not kept, so `Cow::Owned`).
- **A raw pointer to a struct with an error** (`Type::Named`): a `Register`.
  The debug pointer to it stays untyped, as now.
- **Open and undecided types**: no representation. Asking for one is
  `unreachable!`, as `layout` and `held` are today.
- **Types that point to themselves**: a pointer is a `Register` leaf, so the
  layout and loan walks stop there. `debug_type` follows a pointee to
  `DEEPEST_DEBUG_TYPE`, as now.
- **The next kind.** An enum is a new representation, a tag and its variants,
  so it is handled once in each walk. A kind laid out like an existing one,
  such as `map[k]v` as a pointer, answers only the six questions.

## 6. Measures

| | Before | Target |
| --- | --- | --- |
| Functions a new kind must be named in (the probe) | 11 | 6 |
| Lines in those functions | 681 | measured after |
| Functions outside tests that name 3 or more kinds | 44 | measured after |

## 7. How it is checked

- The probe run again: only the six fail to compile.
- Every fixture passes without blessing, the `.ll` and `.mir` dumps included,
  since layouts and debug info do not change. Fixtures under
  `target = "i686-linux"` cover 32-bit widths.
- The compile and language-server reuse tests pass with fingerprints fed by
  id. A test edits a struct read only through a signature and compares with a
  fresh compile.

## 8. Order

1. Fingerprints by id: `Types::hash` goes. Built: production lines +8,
   -137; the probe's 11 are 10.
2. `Representation`, and the walks in `model`: `layout`, `held`,
   `field_placed`, `holders_in`, `holds_loans`.
3. The walks in `lower` and `check`: `add_holders`, `constant_shape`,
   `debug_type`.

Each part keeps every test passing and stops for review.

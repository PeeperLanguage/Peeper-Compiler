# Design page: type facts from one walk

Status: **approved and built, 2026-12-06.** Step 4 of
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
  when it is defined (`StructInternals`), and arrays in arrays are kept flat,
  their base and total count worked out once (`ArrayInternals`, `05c87253`:
  50,000 nested levels checked in 0.06 s, not 6 s). Both stay: what changes
  is where they live.
- After step 3, a `TypeId` means one type for as long as results are reused.
  A compile keeps results only with the table they were made in
  (`compile::run`: a fresh table reuses nothing).

## 3. The design

Revised 2026-12-06, after review. The first version kept `StructInternals`
and `ArrayInternals` inside the shapes (`Record { kept: Option<&StructInternals> }`,
`Repeat(ArrayInternals)`): layout facts named after language kinds, so a new
kind would need its own internals. Neither kind keeps them now.

**Kinds keep only language facts.** `Type::Struct` is its declaration and
arguments; `Type::Array` its element and length. `StructInternals` and
`ArrayInternals` are deleted.

**Each type's representation is kept beside it**, as its openness already is
(`Entry { ty, open }`): written once, when the type is made (`intern`) or a
declared type defined (`define_struct`), and cleared by `undefine`. It is the
core's only data about a type, and names no kind:

```rust
pub enum Representation {
    /// One number: `bool`, integers, floats, `&cstr`, references, raw pointers.
    Register(Class),
    /// An address, then a second word: a slice and `&str` (a length), an
    /// interface reference and an owned interface (a method table).
    TwoWords { second: SecondWord },
    /// Fields at offsets, in memory: a struct and a range.
    Record {
        fields: Box<[TypeId]>,
        offsets: Box<[u64]>,
        size: u64,
        align: u64,
        holders: usize,
        mutable_holder: bool,
    },
    /// `count` values of `base` one after another, in memory: an array. A
    /// repeat of repeats is one repeat, so `base` is never one, and `count`
    /// is `None` while a length is each copy's.
    Repeat { base: TypeId, count: Option<u64> },
    /// No value: an error's type, `void`, a function's.
    Nothing,
}
```

- A struct's field types are its record's: one fact, one place. The checker
  reads them through `Types::members`.
- `Types` is made for one target (`Types::new(&Machine)`), as a record's
  offsets are the target's. `layout` and `field_placed` lose their `target`
  parameter. A compile keeps an earlier table only for the same target, which
  also fixes a table kept across a change of target in an editor session.
- No representation (`None`): a declared name not defined yet, a type
  parameter, an undecided type, and a range of a non-integer (a copy's error,
  reported).

**Each kind answers six questions about itself**, one match each, keeping
`#[deny(clippy::wildcard_enum_match_arm)]` so the compiler names every place a
new kind must answer:

1. `parts`: the types it is made of (as now).
2. `substitute`'s match: the kind built again from new parts (as now).
3. `represent` (new): its representation, from its parts' (a repeat of a
   repeat flattens; a record's fields are laid out by `record`).
4. `borrows`: whether a value is a loan (as now).
5. `is_copy`: its copy rule (as now).
6. `write_real_text`: its text (as now).

**Walks read the representation**, and name no kind: `layout`,
`field_placed`, `holders_in`, `holds_loans` (whose leaf is a value's own loan:
what `borrows` gives, or `Some(true)` for an owned interface), lowering's
`class` (which replaces `layout::held` and `Held`), `add_holders`,
`constant_shape`'s record arm and its test of what is kept in memory, and the
offsets and sizes in `debug_type`.

**Debug info is a seventh question** each kind answers (found in part 3). A
debugger needs what only a kind knows: whether a number is signed and its
exact width (`i24` and `i32` share a register class, as do `bool` and `i8`),
a struct's field names, and an array's length at each level (`[2][3]i32` is
a flat repeat of 6). So `debug_type` keeps one arm per kind, and the lint
keeps naming it to a new kind; an enum, for one, needs its own debug shape.
For the same reason `constant_shape`'s array arm stays per level: a constant
array's value is nested by level, as `a[1][2]` on a constant
(`model/src/thir.rs`) and lowering's copy of a constant into memory
(`lower/src/expression.rs`) walk it.

**`hash` goes** (part 1, built): a fingerprint feeds the `TypeId` itself.

## 4. What this deletes

- `Types::hash` and `hash_value` (part 1).
- `StructInternals`, `ArrayInternals`, `layout::held` and `Held`.
- The per-kind arms of `layout`, `holds_loans`, `holders_in`, `field_placed`,
  `add_holders` and `constant_shape`, and the layout half of `debug_type`.
- The `target` parameter of `layout` and `field_placed` at their callers.

## 5. Hard cases

- **An array of structs holding slices**:
  `Repeat { base: struct }`, whose record holds a `TwoWords`. Layout,
  holders, constant shape and debug info all come from the one walk. No code
  names the pair.
- **A copy named before it is made**: substitution makes `[3]Box<i32>` while
  `Box<i32>` is still a name. Its repeat needs only to know that the element
  is no repeat, which a name never becomes, so it is written then; `Box<i32>`
  gets its record when the copy defines it, under the same id.
- **An array's element** is always made first (`resolve_array_type` resolves
  it as a value type), so a repeat is flat from the start.
- **An owned interface**: `TwoWords` (address, table), and it holds a `&mut`
  loan though it does not borrow (`borrows` is `None`, as now).
- **A range**: a `Record` of `range_fields`, laid out when it is made.
- **A raw pointer to a struct with an error** (`Type::Named`): a `Register`.
  The debug pointer to it stays untyped, as now.
- **Open types**: an open array is a repeat with no count, so the loan walks
  answer for generic signatures as now; asking its layout or holder count is
  `unreachable!`, as now.
- **Types that point to themselves**: a pointer is a `Register` leaf, so the
  layout and loan walks stop there. `debug_type` follows a pointee to
  `DEEPEST_DEBUG_TYPE`, as now.
- **The next kind.** A kind laid out like an existing one, such as `map[k]v`
  as a pointer, answers only the six questions. An enum is a new
  representation, a tag and its variants, handled once in each walk.

## 6. Measures

| | Before | Target | After |
| --- | --- | --- | --- |
| Functions a new kind must be named in (the probe) | 11 | 6, then 7 (debug info, section 3) | 7 |
| Lines in those functions | 681 | | 489 |
| Functions outside tests that name 3 or more kinds | 44 | fewer | 41 |
| Types named after a kind that hold layout facts | 2 | 0 | 0 |

## 7. How it is checked

- The probe run again: only the six, and `debug_type`, fail to compile.
- Every fixture passes without blessing, the `.ll` and `.mir` dumps included,
  since layouts and debug info do not change. Fixtures under
  `target = "i686-linux"` cover 32-bit widths.
- The compile and language-server reuse tests pass.
- A compile test: a table kept from a compile for another target is not
  reused.

## 8. Order

1. Fingerprints by id: `Types::hash` goes. Built: production lines +8,
   -137; the probe's 11 are 10.
2. `Representation` kept beside each type; the internals go; `Types` made for
   one target; the walks in `model` and lowering's `class`. Built, with
   `add_holders` and `constant_shape`'s record arm, as the internals they
   read went. The checker's and lowering's own `target` went too: `Types`
   holds it. A two-word value says what its second word is
   (`SecondWord`), as `&str` is made before `usize`. Production lines in
   `crates` +439, -493; the probe's 10 are 7 (the six, and `debug_type`);
   functions naming 3 or more kinds 44 → 41; the 50,000-level nesting test
   127 s before, 85 s after.
3. `debug_type` takes a two-word value's offsets and size from
   `field_placed` and `layout`, not written out by hand; `constant_shape`
   asks the representation whether a value is kept in memory. Production
   lines +26, -40. A new fixture,
   `test_programs/interfaces/ll_interface_debug_info`, shows a borrowed and
   an owned interface in debug info (none did; it and the slice fixtures
   fail when the offsets are wrong). `constant_shape`'s depth guard has no
   test, before or after: only a constant whose type nests thousands deep
   tells it from the evaluator's own limit.

Each part keeps every test passing and stops for review.

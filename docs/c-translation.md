# Peeper types at the C boundary

Status: design, not built. Read before any code.

## The problem

An `extern` function takes and gives only values that fit one register:
numbers, `bool`, `&cstr`, references and raw pointers
(`resolve_signature_type` in `crates/check/src/functions.rs`). Everything
else is refused. So C code cannot read or build a Peeper optional, enum,
struct or slice, and Peeper code cannot hand one to C:

```peeper
struct Reading { sensor: u8, value: ?f64 }

#[extern("store")]
fn store(reading: &Reading); // refused today: a struct holding an optional
```

No program needs this yet: every `extern` today calls Peeper's own runtime,
whose functions use plain numbers and pointers. The need starts with a C
library given Peeper data, or a Peeper library called from C. Build this
only with such a program in hand.

## The idea

Peeper code keeps its own types at the boundary. A translation layer gives
each type a form C understands, and tells C that form.

Almost no data needs converting, because Peeper's layouts already follow
C's struct rules (`crates/model/src/layout.rs`):

| Peeper type | Peeper layout | The same bytes in C |
| --- | --- | --- |
| struct | fields in order, each at its alignment, size rounded up (`record`) | `struct { ... }` |
| enum, `?T` | a tag, then one payload slot at the payloads' alignment (`variants`) | `struct { uint8_t tag; union { ... } payload; }` |
| slice, `&str` | an address, then a length | `struct { T *ptr; size_t len; }` |
| array | elements one after another | `T name[n]` |

The tag is `uint8_t` up to 256 cases, then `uint16_t`, then `uint32_t`. An
optional's cases are `none` at 0, then the value at 1.

Alignment is per machine. On i686, C aligns 64-bit integers and `double` to
4 bytes inside a struct, and Peeper does the same (`i64_align` in
`crates/base/machine/src/lib.rs`). Measured with clang 23 for
`struct { uint8_t a; int64_t b; double c; }`:

| Machine | `b` at | `c` at | size |
| --- | --- | --- | --- |
| i686-linux | 4 | 12 | 20 |
| x86_64-linux | 8 | 16 | 24 |
| aarch64-linux | 8 | 16 | 24 |

The macOS and Windows machines are not measured yet.

## One owner

A type's `Representation` decides its C form. Three readers use it, and
nothing else decides it:

1. **The checker** asks whether the type has a C form, by reference or by
   value, and refuses it otherwise.
2. **`c_abi.rs`** in `lower` says how each machine passes it.
3. **The header writer** writes its C definition.

A new type gets its C form from its layout. No rule names a type.

## The three parts

### 1. A header for C

C cannot read a struct it has no definition for. The compiler writes a C
header with a definition for each type a project's `extern` functions use,
and for each type inside those, each after the types it holds:

```c
struct peeper_opt_f64 {
    uint8_t tag; /* 0: none, 1: value */
    double value;
};

struct peeper_Reading {
    uint8_t sensor;
    struct peeper_opt_f64 value;
};
```

Each copy of a generic type, and each `?T`, is its own struct, with a
name built from its type arguments.

### 2. By reference: no copy

A `&T` or `&mut T` handed to C is a pointer to exactly the struct in the
header. The checker lets these types through when they are behind a
reference. References to values holding loans stay refused, since C could
keep them where no loan follows.

### 3. By value: each machine's rules

Each machine passes a struct by value in its own way: in registers, split,
or in memory. That is the same job as plain structs by value, which the
shortcut in `resolve_signature_type` already names. It belongs in
`c_abi.rs`, measured against clang for each machine, as its integer rules
already are.

## Stays refused

- Interfaces, owned or borrowed: C cannot call through Peeper's method
  table.
- Function values.
- Integers wider than C has on the machine.

## Open questions

- Who writes the header, and when: a `peeper` command, or part of a build.
- Names in the header: how a module path and type arguments are spelled.
- C's own types whose size differs by machine (`long`, `char`'s sign,
  `wchar_t`): their own Peeper types (`clong`, `cchar`, `cwchar`), each its
  own integer type that needs `as`, so a program compiles on every machine
  or on none.

## Order

1. A real program that needs it.
2. By reference, with the header: no change to how values are passed.
3. By value, one machine at a time, each measured against clang.

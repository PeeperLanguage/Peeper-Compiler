# Enums, and `?T` on top of them

Status: enums and `?T` on top of them are built as this page describes,
except what "Not yet" lists.

## Programs that need them

A value that is one of a few kinds, each kind with its own data, has no type
today. A lexer's token, a parser's node, a state machine, and a result that
is a value or an error are all written as a struct with a kind number and
fields that are only sometimes meaningful:

```peeper
struct Token { kind: i32, number: i64, start: usize }   // `number` only when kind == 1
```

Nothing stops reading `number` of a token that is not a number, and nothing
reports a kind a `for` over the kinds forgot. `?T`, a value or nothing, is the
same problem with two kinds.

## Declaration

```peeper
struct Size { width: f64, height: f64 }

enum Shape {
    Empty,
    Circle: f64,
    Rectangle: Size,
}

enum Result<T> {
    Ok: T,
    Failed: i32,
}
```

- Each case has a name and at most one payload, of any type: a struct for
  several values.
- Cases are in written order. That order is the order `match` checks
  coverage in, and nothing else depends on it.
- An enum takes type and `const` parameters as a struct does, with the same
  rules for copies.
- An enum has methods as a struct does (`fn Shape::Area(&self) -> f64`), and
  satisfies an interface the same way: by having its methods.

## Values

```peeper
let empty = Shape::Empty;
let circle = Shape::Circle::(2.0);
let box = Shape::Rectangle::{ width = 3.0, height = 4.0 };
let ok = Result::<i32>::Ok::(5);
```

- A case without a payload is written by its path.
- `Case::(value)` gives a case its payload, of any type.
- `Case::{ fields }` is `Case::(.{ fields })`: the struct literal is built
  as the payload type, as `.{ }` is built as any type it is expected to
  have. A payload that is no struct is an error, as `let x: i32 = .{ }` is.
- A payload for a case without one, or none for a case with one, is an error.
- The case is always written in full, `Enum::Case`. A shorter form inferred
  from the expected type (`.Circle::(2.0)`) is left for later.

## Testing a case: `is`

```peeper
if shape is Shape::Circle {
    println("round");
}
```

`value is Enum::Case` is a `bool`. It reads the case and nothing else: it does
not move the value and gives no name to the payload.

## Reading a payload: `match`

`match` is a statement. It takes a value of any type. Its arms are tried
in order, and each is a pattern, `=>` and a block:

```peeper
fn Area(shape: Shape) -> f64 {
    match shape {
        Shape::Circle::(radius) => {
            return 3.14 * radius * radius;
        }
        Shape::Rectangle::(size) => {
            return size.width * size.height;
        }
        Shape::Empty => {
            return 0.0;
        }
    }
}
```

A pattern is written as the value it matches is built:

| Pattern | Matches | Names |
|---|---|---|
| `Case` | the case | nothing |
| `Case::(name)` | the case | `name`: the payload |
| `Case::{ a, b as c, ... }` | the case | a local per listed field of a struct payload |
| `Case::(_)` | the case | nothing |
| `Case::(Inner::Case ...)` | the case, whose payload is that case of its enum | as the inner pattern |
| `Case::(none)` | the case, whose payload is a `?T` holding nothing | nothing |
| `Case::(?inner)` | the case, whose payload is a `?T` holding a value `inner` matches | what `inner` names |
| `1`, `-1`, `2.5`, `true`, `Limit` | a value known when compiling, a literal or a `const`, compared as `==` compares | nothing |
| `.{ a, b as c, ... }` | a struct value | a local per listed field |
| `name` | any value, when no `const` is named `name` | `name`: the value |
| `_` | whatever no arm before it matched | nothing |

Every pattern applies wherever a value of its type is matched: as the
subject, or as a payload (`Case::(1)`, `?Limit`). A value pattern needs `==`
on its type; `none` against a type that is not an optional is that type's
`none`, such as a raw pointer's null.

`Case::{ ... }` and `Case::(.{ ... })` list fields as the destructure
statement does (`let .{ a, b as c, ... } = value;`): each field once, and
one `...` for the fields left out.

**Coverage.** Every value must be matched: by a last `_` or name arm, by
every case of a type with cases, or by every value of a type whose values
can be listed (`true` and `false` cover a `bool`). A missing case is an
error naming it, so adding a case to an enum points at every `match` that
does not handle it. An arm that can never match, a case or value already
fully matched before it, is an error too. A case is fully matched by one
arm without a deeper pattern, or by arms whose deeper patterns together
cover its payload.

**Names are locals.** `Case::(name)` moves or copies the payload into a new
local, as `let` would. When a name takes a value that does not copy, the
whole subject moves, once its names are set: after the arm, the subject is
moved, as after passing it to a call.
`match &shape` and `match &mut shape` match through a reference: each name is
then a `&` or `&mut` reference into the payload, and the subject stays where
it is, under the usual loan rules.

**No reading by the variable's name.** After `if shape is Shape::Circle`,
`shape` is still a `Shape`; its payload is read only through `match`. One way
to read a payload keeps the type of a name the same everywhere it is used.

## Copying, comparing, constants, C

- An enum value moves, as a struct value does: neither copies.
- `==` is not defined on enums, as on structs; `is` and `match` compare
  cases, so a value pattern does not apply to an enum.
- Enum values and `is` tests are constants when their parts are: compile-time
  evaluation runs the same lowered code.
- Enums are refused in `extern` signatures, as structs are.
- `print` takes no enum, as it takes no struct.

## Layout

An enum value is a tag, then one payload slot that every case shares:

```text
Shape: [tag: u8][payload: max(size of f64, size of Size)]
```

- The tag is the case's place in the declaration, in the narrowest unsigned
  integer that holds every case: `u8` up to 256 cases.
- The payload slot is as big as the largest payload and aligned as the most
  aligned one; only the current case's payload is in it.
- The value's alignment is the larger of the tag's and the slot's, and its
  size is rounded up to it, as a struct's is.
- A payload that holds references is checked as a struct's field that holds
  them. The loan check does not read the tag, so a value holds the loans of
  the payload it was given until it is set again, whatever case it is
  tested to be.

This is a new shape in `model::layout::Representation`, beside `Record` and
`Repeat`: the tag's class, the slot's offset, the size and alignment, and
each case's payload type. Like every shape there, it is worked out once when
the type is made, and the walks over values read the shape, not the kind.

### What each phase does

| Phase | Work |
|---|---|
| Parser | `Path::( )` and `Path::{ }` as values and patterns, kept with their path, which the checker resolves to a type or a case; no `with` keyword |
| Checker | the enum type and its cases; the three expressions; `match` coverage and patterns |
| THIR | a variant literal, a case test, and the payload of a case as a place, like a field; a `match` becomes tests and blocks |
| Lowering | write the tag and the payload; read the tag; reach the payload at its offset, typed as the case's payload; moving a payload out copies it and marks the whole enum moved, the outermost one when payloads nest |
| Flow | none: it sees the whole enum moved, never a part |
| MIR, LLVM | none: tags and payloads are loads and stores at offsets of known classes |
| Interpreter | reads an enum constant back by its tag: the tag, then that case's payload |

Because MIR knows only loads, stores and offsets, enums reach the backends
with no new instruction.

## `?T` on top

`?T` keeps its own syntax and meaning. It is an enum the language owns, with
two cases: one without a payload, written `none`, and one whose payload is a
`T`, which has no name in the source.

- `none` is a `?T` for any `T` the context asks for.
- A `T` is a `?T` where a `?T` is expected: `return index;` in a function that
  returns `?usize`.
- Where a `?T` is expected, any value but `none` is checked as a `T`, so
  `let small: ?u8 = 200;` and `let p: ?Point = .{ x = 1, y = 2 };` work.
- `value orelse fallback` reads the payload or gives the fallback, a value or
  a block that leaves. The fallback runs only when needed. `orelse` groups to
  the right: `a orelse b orelse 0` is `a orelse (b orelse 0)`. Through a
  reference, `&maybe orelse ...` or `&mut maybe orelse ...`, the optional
  stays where it is and the result is a reference to what it holds, so the
  fallback is a reference too.
- `??T` is an optional of an optional, so `none` of the outer one and `none`
  of the inner one stay apart; a generic `fn First<T>(items: &[]T) -> ?T`
  given optionals can still tell an empty list from a missing first item.
- `?T` is laid out by the enum rule: a tag and a slot for the `T`.
- `match` takes a `?T` apart with two patterns: `none`, and `?pattern` for
  the payload (`?n`, `?_`, `?.{ x, y }`, `??n` for a `??T`). The coverage
  rule is the enum's: an arm for each, or a last `_`. A payload that is a
  `?T` is matched the same way: `Case::(none)`, `Case::(?n)`.
- Methods on `?T`, such as helpers, come later: a method's type must be
  declared in its module, so they need the rule that `core:global` holds the
  built-in types and declares their methods.

## Not yet

Each is refused with T0043 where it is written.

- A payload type written in place (`Rectangle: struct { width: f64, height: f64 }`):
  struct and enum types without a name are not supported anywhere yet. When
  they are, a named struct with the same fields is still another type: only
  `.{ }` builds such a payload.

Moving a payload that does not copy out of a field (`match holder.shape`) is
refused, as moving any field out of its struct is; `match &holder.shape`
lends it.

## Open points

1. **A shorter case form** inferred from the expected type,
   `.Circle::(2.0)`, as `.{ }` is for structs.
2. **`?&T` as one pointer**, with null for `none` and no tag. The shape is
   chosen per type, so this can be added without changing any program.
3. **Equality** on enums whose payloads all have it.

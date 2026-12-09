# Enums, and `?T` on top of them

Status: PROPOSAL, for the owner's review. Nothing here is built. The parser
reads declarations, `is` and `match` today
(`crates/syntax/parser/src/concepts/enums.rs`), but a payload with `with`,
which this page replaces with `::( )` and `::{ }`. The checker refuses each
form with T0043 (`crates/check/src/concepts/enums.rs`).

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
enum Shape {
    Empty,
    Circle: f64,
    Rectangle: { width: f64, height: f64 },
}

enum Result<T> {
    Ok: T,
    Failed: i32,
}
```

- Each case has a name and at most one payload, of any type: a struct for
  several values.
- `{ width: f64, height: f64 }` is a struct type. In any type position,
  `{ fields }` is read as a struct type, so the `struct` keyword is not
  needed there; it belongs only before the name of a struct declaration
  (`struct Size { ... }`). This is a change to every type position, not to
  enums alone, and it is made in the parser: a type that starts with `{`
  reads the same fields `struct {` reads today
  (`crates/syntax/parser/src/concepts/structs.rs`).
- `struct { ... }` written in a type position is still valid and means the
  same struct type. It is a matter of convention: Peeper gives an `info`
  note, not an error, with a fix that deletes `struct`, as it notes an
  import of the prelude that is not needed (S0004).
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
- `Case::{ fields }` is the typed struct literal, `Point::{ x = 1 }`, with
  the case where the struct's type stands: it builds a struct payload. It is
  no new rule, so a struct payload needs no second way to be written.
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

`match` is a statement. Its arms are tried in order, and each is a case
pattern, `=>` and a block:

```peeper
fn Area(shape: Shape) -> f64 {
    match shape {
        Shape::Circle::(radius) => {
            return 3.14 * radius * radius;
        }
        Shape::Rectangle::{ width, height } => {
            return width * height;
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
| `Case::{ a, b as c, _ }` | the case | a local per listed field of a struct payload |
| `Case::(_)` | the case | nothing |
| `Case::(Inner::Case ...)` | the case, whose payload is that case of its enum | as the inner pattern |
| `Case::(none)` | the case, whose payload is a `?T` holding nothing | nothing |
| `_` | whatever no arm before it matched | nothing |

`Case::{ ... }` lists fields as the destructure statement does
(`let .{ a, b as c, _ } = value;`).

**Coverage.** Every case must be matched, or a last `_` arm takes the rest.
A missing case is an error naming it, so adding a case to an enum points at
every `match` that does not handle it. An arm that can never match, a case
already fully matched before it, is an error too. A case is fully matched by
one arm without a deeper pattern, or by arms whose deeper patterns together
cover its payload.

**Names are locals.** `Case::(name)` moves or copies the payload into a new
local, as `let` would. Moving a payload that does not copy moves the whole
subject: after the arm, the subject is moved, as after passing it to a call.
`match &shape` and `match &mut shape` match through a reference: each name is
then a `&` or `&mut` reference into the payload, and the subject stays where
it is, under the usual loan rules.

**No reading by the variable's name.** After `if shape is Shape::Circle`,
`shape` is still a `Shape`; its payload is read only through `match`. One way
to read a payload keeps the type of a name the same everywhere it is used.

## Copying, comparing, constants, C

- An enum copies when every payload copies, as a struct copies when every
  field does.
- `==` is not defined on enums, as on structs; `is` and `match` compare cases.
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

This is a new shape in `model::layout::Representation`, beside `Record` and
`Repeat`: the tag's class, the slot's offset, the size and alignment, and
each case's payload type. Like every shape there, it is worked out once when
the type is made, and the walks over values read the shape, not the kind.

### What each phase does

| Phase | Work |
|---|---|
| Parser | a type that starts with `{` is a struct type, and `struct {` there gets an `info` note with a fix; `Case::( )` as a value and a pattern; `Case::{ }` as a pattern (as a value it is read today); `with` goes, and with it the keyword, which nothing else uses |
| Checker | the enum type and its cases; the three expressions; `match` coverage and patterns |
| THIR | a variant literal, a case test, and the payload of a case as a place, like a field; a `match` becomes tests and blocks |
| Lowering | write the tag and the payload; read the tag; reach the payload at its offset, typed as the case's payload |
| Flow | moving a payload moves its subject (today a move out of a part is T0035) |
| MIR, interpreter, LLVM | none: tags and payloads are loads and stores at offsets of known classes |

Because MIR knows only loads, stores and offsets, enums reach the backends
with no new instruction.

## `?T` on top

`?T` keeps its own syntax and meaning. It is an enum the language owns, with
two cases: one without a payload, written `none`, and one whose payload is a
`T`, which has no name in the source.

- `none` is a `?T` for any `T` the context asks for.
- A `T` is a `?T` where a `?T` is expected: `return index;` in a function that
  returns `?usize`.
- `value orelse fallback` reads the payload or gives the fallback, a value or
  a block that leaves. The fallback runs only when needed.
- `??T` is an optional of an optional, so `none` of the outer one and `none`
  of the inner one stay apart; a generic `fn First<T>(items: &[]T) -> ?T`
  given optionals can still tell an empty list from a missing first item.
  The parser's comment that `??T` changes nothing is changed with this.
- `?T` is laid out by the enum rule: a tag and a slot for the `T`.
- Methods on `?T`, such as helpers, come later: a method's type must be
  declared in its module, so they need the rule that `core:global` holds the
  built-in types and declares their methods.

## Open points

1. **Matching a `?T`.** `orelse` covers reading one. A `match` over a `?T`
   needs an arm for the payload case, which has no name: perhaps
   `none => { }` and `value => { }`, where a plain name binds the payload.
2. **A shorter case form** inferred from the expected type,
   `.Circle::(2.0)`, as `.{ }` is for structs.
3. **`?&T` as one pointer**, with null for `none` and no tag. The shape is
   chosen per type, so this can be added without changing any program.
4. **Equality** on enums whose payloads all have it.

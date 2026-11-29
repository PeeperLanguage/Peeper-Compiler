# Progress

Which language features the Rust compiler handles. Rows last checked
2026-11-24: Structs, Methods, Interfaces, Generics, Paths, Pipes and the
allocator; the other rows are as of `70f9e8b6` (2026-10-28).

- **Done:** checked, lowered to MIR and LLVM, runs, with test programs.
- **Partly done:** works, but some uses are still rejected.
- **Not done:** the parser reads it, but `check` reports
  "... are not supported yet" (T0043).

`examples/` has one program per done feature. `TODO.md` lists the
toolchain and release work.

## Done

| Feature | What works |
| --- | --- |
| Functions | Parameters, results, calls; `main`'s `i32` result is the exit code. |
| Numbers | `i1` to `i8388608` and the same `u` widths, `usize`, `f32`, `f64`, `bool`; literal suffixes; constant folding. |
| Casts | `value as T` between every number type and `bool`. |
| Constants | `const` at the top level and in blocks, computed while compiling. |
| Variables | `let`, `let mut`, a `let` with no value that is set later, block scopes; `+=`, `-=`, `*=`, `/=`, `%=`. |
| Conditions | `if` / `else if` / `else`, and `&&`, `\|\|`, `!`, with short-circuit evaluation. |
| Loops | `for { }`, `for cond { }`, `for v in range/array/slice`, `break`, `continue`. |
| Ranges | `a..b`, `a..=b`, `:step`, counting down; `range[T]` values that can be kept, passed and returned. |
| Type aliases | `type Name = T`, in any order, with cycle errors. |
| Modules | Many files, `package:path` imports, exports, the prelude, cycle errors with the path. |
| Moves and loans | Rust-like checks on MIR: use after move, use before set, `&mut` exclusivity, borrows that end at their last use, two-phase `&mut` call arguments. |
| Warnings | Unreachable code; an inner `let` that hides an outer `mut` variable. |
| Targets | `-target <name>`, and 32-bit targets (the `run_i686_slices` fixture). |
| Pipes | `value \|> f(arguments)`, the call `f(value, arguments)`; a method takes the value after its `self`. |

## Partly done

| Feature | What works | What is left |
| --- | --- | --- |
| Arrays | `[N]T`, literals, `[_]T`, index with a run-time bounds check, `.len`, spreads `a...`, printing. | Arrays of references or slices; a range as an index. `.len` will later be a free function. |
| Structs | Declarations, literals `Name::{ }` and `.{ }`, field reads and writes, moves, by-value parameters and results, references and slices in fields, generic structs `Box<T>`. | Struct types written inline. |
| Methods | `fn Point::name` for any declared type, with `self`, `&self` or `&mut self`; `fn Box<T>::name` for a generic type, called as `Box::<i32>::name()` when the arguments do not say what `T` is. | Methods of built-in types (`i32`, slices, `str`); methods for a family of types, `fn<T> T::name where ...`. |
| Interfaces | `iface`, matched automatically by any type with its methods; `&Shape` and `&mut Shape` references; owned interface values; `where T: Shape`. | Owned interfaces as type arguments; interfaces in `extern` functions; C functions as interface methods. |
| Generics | Generic functions `<T>`, generic structs, `const` parameters, `where` with interfaces and `bool` expressions. | Generic aliases. |
| References | `&x`, `&mut x`, `.*`, field access through a reference, returning a reference; `&make()` and `make()[i]`, whose value ends with its statement unless a `let` keeps it, as in Rust. | References to references or to slices; references in structs and arrays; parameters that share one origin. |
| Slices | `&[]T`, `&mut []T`, `&a[i..j]`, `&s[i..j]`, `for v in s`, `[N]T{s...}`, variadic `...T` and `...mut T` parameters, bounds checks. | Slices of slices or of references. |
| Pointers | Raw pointers `*T`, `rawptr`, `@x`, `.*`, `none`; the allocator interface (`test_programs/allocators/`). | `*T` stays a raw pointer: there is no owning pointer type. |
| Ownership | Moves and loans (see Done). | Drop insertion, for containers, which own their heap buffers. |
| Strings | `c"..."` as `&cstr`; `"..."` as `&str`, a view of the literal's bytes: a value in variables, fields, arrays, parameters and constants, with `.len` (beta). | Comparing, indexing or slicing a `&str`; owned `string`, `byte`/`char`, character literals, run-time strings. |
| Printing | `print` and `println` for numbers, `bool`, `&cstr`, `&str`, raw pointers, arrays, structs and references to them. | Temporary: arrays and structs will print through a trait or interface later. |
| `panic` | `panic "message"`, exit code 101; run-time check failures panic too. | Messages other than a string literal. |
| Compile-time calls | Functions with numbers, `bool`, variables, loops, branches, calls and panics. | Structs, arrays, references and printing at compile time. |
| C functions | `#[extern("name")]` with numbers, `bool`, `&cstr` and pointers. | Structs, arrays, ranges and slices in extern signatures (the C ABI rules); one calling convention. |
| Paths | `module::Name` for another module's constants, functions and types (`geometry::Area(...)`, `geometry::Point`); `Point::name` and `Box::<i32>::name` for a type's functions. | Type arguments anywhere but after the type of a function (`a::<T>::b`); paths into enums (`Color::Red`). |

## Not done

The parser already reads all of these.

| Feature | Notes |
| --- | --- |
| Enums | Enum declarations, variant literals, `match`, `is`. |
| Optionals | `?T`, `orelse`. The plan makes `Option` a compiler-known generic enum. |
| Function values | Function types, functions as values, calls of computed functions. |
| Default parameters | `fn f(x: i32 = 1)`. |
| Destructuring | Destructuring `let`. |
| Block expressions | A block used as a value. |
| Dependencies | `[dependencies]` in `peeper.toml` and `peeper.lock`; the design is waiting on the owner's answers. |

## Planned order

The allocator, lifetimes of references stored in structs, methods,
interfaces and generics are done. Left:

1. Methods for all types: built-in types' methods in `core:global`, then
   methods for a family of types, `fn<T> T::name where ...`.
2. Enums and `match`, with `Option` as `?T`.
3. Strings.
4. Port the Go compiler's fixtures from the `legacy` branch. On 2026-10-24 the
   Rust compiler accepted 19 of its 146 positive fixtures.

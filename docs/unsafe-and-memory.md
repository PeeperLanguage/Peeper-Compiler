# Unsafe code, optionals and run-time memory

Status: PROPOSAL, for the owner's review. Built: `unsafe` statements and
`unsafe fn` (error T0045), and optionals (`docs/enums.md`, "`?T` on top").

## The problems

1. **Raw pointers are followed anywhere, with no mark.** Each of these is
   accepted today and fails when it runs:

   ```peeper
   let q: *i32 = none;
   println(q.*);                 // segfault

   let mut x: u8 = 1;
   let p = @x as *i64;
   p.* = 123456789;              // writes 8 bytes into 1: memory corrupted

   let r = &x;
   let w = @x;
   w.* = 7;                      // `r` sees its value change while it is a `&`
   ```

   A reader cannot find the lines that may break memory.

2. **Nothing forces a check for a missing value.** `Allocate` gives `none`
   when it has no room, and the caller may follow it anyway.

3. **Data whose length is known only when the program runs cannot be
   made.** A library cannot turn a block of memory into a slice, cannot move
   a value out of memory, and a reference it makes from memory forgets what
   it borrows from, so this is accepted:

   ```peeper
   let p = memory::New(Point, &mut arena);
   arena.Reset();
   println(p.x);                 // reads memory the arena gave back
   ```

## Rules

### Unsafe operations

Exactly two operations are unsafe:

1. **Following a raw pointer**, in every form: `p.*` read or written, a
   field `p.x`, a method `p.Get()`, an index `p[i]`, a slice `p[a..b]`, and
   moving a value out with `p.*`.
2. **Calling an `extern` function**, or an `unsafe fn`.

Making a raw pointer (`@x`), casting it and adding to it stay safe: none of
them reads memory, and each failure above happens at the line that follows
the pointer.

An unsafe operation is accepted only in the statement after `unsafe`. That
statement may be a block; a `let` keeps its name visible after it:

```peeper
fn Swap(a: *i32, b: *i32) {
    unsafe {
        let kept = a.*;
        a.* = b.*;
        b.* = kept;
    }
}

fn Read(p: *i32) -> i32 {
    unsafe let value = p.*;
    return value + 1;
}
```

A block alone would end the name `value`: a block is not an expression, so
`let value = unsafe { p.* };` cannot be written.

A function whose callers must keep a promise the checker cannot see is an
`unsafe fn`. Calling it is unsafe. Its body is checked like any other: its
own unsafe operations are still marked, so every unsafe line is.

```peeper
unsafe fn Fill(place: *i32, count: usize, value: i32) {
    unsafe {
        for i in 0..count {
            ((place as rawptr + i * size_of(i32)) as *i32).* = value;
        }
    }
}
```

Every `extern` function is unsafe to call. A library makes one safe by
wrapping it; there is no syntax for a safe `extern`:

```peeper
#[extern("peeper_rt_v1_exit")]
fn exit(code: i32);

fn Exit(code: i32) {
    unsafe {
        exit(code);
    }
}
```

### Optionals

`?T` is a `T` or `none`. Its value is used only through `orelse`, whose right
side is a value or a block that leaves (`return`, `break`, `continue`,
`panic`), or through `match` with `none` and `?pattern` arms.

```peeper
fn Find(items: &[]i32, wanted: i32) -> ?usize {
    for i in 0..items.len {
        if items[i] == wanted {
            return i;
        }
    }
    return none;
}

fn main() {
    let numbers: [3]i32 = [4, 8, 9];
    let at = Find(&numbers, 8) orelse 0;
    let other = Find(&numbers, 5) orelse { return; };
    let first = Find(&numbers, 1) orelse Find(&numbers, 4) orelse 0;
}
```

The fallback runs only when the left side is `none`. Raw pointers keep
`none` as a value of their own and are not optionals: following one is
already unsafe.

### Memory

Three rules let library code build run-time data. The first two are forms of
following a raw pointer, so they are unsafe:

1. **A slice from memory.** A range index on a `*T` gives a slice:
   `&mut p[0..n]` is a `&mut []T` of the `n` values from `p`.
2. **Moving out of memory.** `p.*` on a `*T` may move the value out. The
   memory is not marked as empty: the code that follows the pointer keeps
   track of it. Through `&T` and `&mut T` a move out stays refused.
3. **Trusting `in`.** When a result is built from a raw pointer, the checker
   cannot see what it borrows from, so it takes the written `in` as the
   borrow and holds every caller to it.

Allocators take `&self` to hand out memory and `&mut self` to take all of it
back, so many pieces share one allocator while `Reset` waits for all of them:

```peeper
iface Allocator {
    fn Allocate(&self, size: usize, align: usize) -> rawptr,
    fn Realloc(&self, memory: rawptr, old_size: usize, new_size: usize, align: usize) -> rawptr,
    fn Free(&self, memory: rawptr)
}

fn New(const T: type, allocator: &Allocator, value: T) -> ?&mut T in allocator {
    let memory = allocator.Allocate(size_of(T), align_of(T));
    if memory == none {
        return none;
    }
    unsafe {
        let place = memory as *T;
        place.* = value;
        return &mut place.*;
    }
}
```

## A growing list, as library code

No compiler code names it.

```peeper
import "core:memory";

struct Vec<T> { alloc: &memory::Allocator, items: rawptr, count: usize, capacity: usize }

fn New(const T: type, alloc: &memory::Allocator) -> Vec<T> {
    return Vec::<T>::{ alloc = alloc, items = none, count = 0, capacity = 0 };
}

fn Vec<T>::Push(&mut self, value: T) {
    if self.count == self.capacity {
        let mut grown: usize = 4;
        if self.capacity > 0 {
            grown = self.capacity * 2;
        }
        let size = size_of(T);
        let moved = self.alloc.Realloc(self.items, self.capacity * size, grown * size, align_of(T));
        if moved == none {
            panic "out of memory";
        }
        self.items = moved;
        self.capacity = grown;
    }
    unsafe {
        ((self.items + self.count * size_of(T)) as *T).* = value;
    }
    self.count = self.count + 1;
}

fn Vec<T>::Pop(&mut self) -> ?T {
    if self.count == 0 {
        return none;
    }
    self.count = self.count - 1;
    unsafe {
        return ((self.items + self.count * size_of(T)) as *T).*;
    }
}

fn Vec<T>::Items(&mut self) -> &mut []T in self {
    unsafe {
        return &mut (self.items as *T)[0..self.count];
    }
}
```

User code has no `unsafe`:

```peeper
import "core:memory";
import "core:vec";

struct Point { x: i32 }

fn main() {
    let mut arena = memory::Arena::New(4096);

    let mut list = vec::New(i32, &arena);
    list.Push(3);
    list.Push(1);
    QuickSort(list.Items());
    let last = list.Pop() orelse 0;

    let p = memory::New(Point, &arena, Point::{ x = 1 }) orelse { panic "out of memory"; };
    p.x = 2;

    arena.Reset();                // error: `arena` is borrowed by `list` and `p`
    println(last, p.x);
}
```

And the borrow rules stop a slice from outliving a move of the block:

```peeper
let items = list.Items();
list.Push(9);                     // error: `list` is borrowed by `items`
println(items[0]);
```

## What changes

| Part | Change |
| --- | --- |
| Lexer, parser | `unsafe` statements and `unsafe fn`; `?T` and `orelse` are parsed already |
| Checker | the two unsafe operations outside a block; `?T` and `orelse` (refused today with T0043); a range index on `*T` (T0043 today) |
| Flow | a move out through `*T` (T0035 today, `crates/flow/src/variable_state.rs:373`); the `in` borrow of a result built from a raw pointer |
| Lowering, MIR, interpreter, LLVM | `?T` values and `orelse`; a slice built from an address and a length |
| `core:memory` | `Allocator` methods take `&self`; `New` returns `?&mut T in allocator`; its 7 lines that follow pointers go in `unsafe` |
| Test programs | 47 of 352 use raw pointers or `extern` and need `unsafe` |
| Editor grammars | `unsafe`, `?T`, `orelse` in tree-sitter-peeper, language-support and the VS Code extension |

## Open points

1. **Cleanup at the end of a scope.** Without it, memory from the heap is
   given back by hand. It needs a declaration form of its own: a method name
   or a library interface would make the compiler treat a library item
   specially.
2. **The arena's counters.** With `Allocate(&self)`, `used` can change only
   through a raw pointer the arena holds to its own counters.
3. **Raw memory that holds references** (`Vec<&i32>`) stays refused (T0043).
4. **`list[i]`** on a user type has no syntax; it is `list.Items()[i]`.

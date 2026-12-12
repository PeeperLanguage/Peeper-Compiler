//! The tokens the lexer produces.

use source::Span;

/// One token: its kind and where its text is. The text itself is the file's
/// text at `span`; literal values are decoded later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

/// Declares every token kind once, with its text: the `TokenKind` enum,
/// `TokenKind::text`, and the lexer's `OPERATORS`, `KEYWORDS` and `NAMES`
/// lists, which hold the kinds after the `#[operators]`, `#[keywords]` and
/// `#[names]` headers, in the order written. Each keyword and name has a doc
/// comment, and a named kind or an operator may have one, which
/// `TokenKind::doc` gives.
macro_rules! tokens {
    (pub enum TokenKind {
        $(
            $(#[doc = $named_doc:literal] $(#[doc = $named_doc_more:literal])*)?
            $named:ident = $named_text:literal,
        )*
        #[operators]
        $(
            $(#[doc = $operator_doc:literal] $(#[doc = $operator_doc_more:literal])*)?
            $operator:ident = $operator_text:literal,
        )*
        #[keywords]
        $(
            #[doc = $keyword_doc:literal]
            $(#[doc = $keyword_doc_more:literal])*
            $keyword:ident = $keyword_text:literal,
        )*
        #[names]
        $(
            #[doc = $name_doc:literal]
            $(#[doc = $name_doc_more:literal])*
            $name:ident = $name_text:literal,
        )*
    }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[repr(u8)] // parser tables are indexed by kind
        pub enum TokenKind {
            $(
                $(#[doc = $named_doc] $(#[doc = $named_doc_more])*)?
                $named,
            )*
            $(
                $(#[doc = $operator_doc] $(#[doc = $operator_doc_more])*)?
                $operator,
            )*
            $(
                #[doc = $keyword_doc]
                $(#[doc = $keyword_doc_more])*
                $keyword,
            )*
            $(
                #[doc = $name_doc]
                $(#[doc = $name_doc_more])*
                $name,
            )*
        }

        impl TokenKind {
            /// The text of this kind: a keyword's or operator's spelling, or for
            /// a named kind the words messages use for it.
            pub const fn text(self) -> &'static str {
                match self {
                    $(TokenKind::$named => $named_text,)*
                    $(TokenKind::$operator => $operator_text,)*
                    $(TokenKind::$keyword => $keyword_text,)*
                    $(TokenKind::$name => $name_text,)*
                }
            }

            /// What this keyword, operator or literal is, as Markdown: a first
            /// line that says it, then more and an example; `None` for a token
            /// without a doc. Each line keeps the space after its `///`, which
            /// Markdown drops.
            pub const fn doc(self) -> Option<&'static str> {
                match self {
                    $($(
                        TokenKind::$named => {
                            Some(concat!($named_doc $(, "\n", $named_doc_more)*))
                        }
                    )?)*
                    $($(
                        TokenKind::$operator => {
                            Some(concat!($operator_doc $(, "\n", $operator_doc_more)*))
                        }
                    )?)*
                    $(
                        TokenKind::$keyword => {
                            Some(concat!($keyword_doc $(, "\n", $keyword_doc_more)*))
                        }
                    )*
                    $(
                        TokenKind::$name => {
                            Some(concat!($name_doc $(, "\n", $name_doc_more)*))
                        }
                    )*
                    _ => None,
                }
            }
        }

        pub const OPERATORS: &[TokenKind] = &[$(TokenKind::$operator,)*];
        pub const KEYWORDS: &[TokenKind] = &[$(TokenKind::$keyword,)*];
        pub const NAMES: &[TokenKind] = &[$(TokenKind::$name,)*];
    };
}

tokens! {
    pub enum TokenKind {

        // Kinds whose text varies: `text` describes them.
        Eof = "end of file",
        Ident = "identifier",
        /// A number literal.
        ///
        /// Without a suffix it takes the type its place expects, if it can: a whole number an integer type, and a base-10 number a float type; elsewhere it is `i32`, or `f64` with a `.` or an exponent; the digits after the `.` may be left out, `1.`, unless a suffix follows: `4.0f64`. A suffix names the type, as in `0xFFu8` or `7f32`. The value must fit the type, and a `-` right before the literal counts: `-128` fits `i8`.
        ///
        /// `0x`, `0o` and `0b` start a base-16, base-8 and base-2 number, and `_` may separate digits.
        ///
        /// ```peeper
        /// let count = 42;      // i32
        /// let half = 2.5;      // f64
        /// let one = 1.;        // 1.0
        /// let byte = 0xFFu8;   // 255
        /// let small: u8 = 200; // u8
        /// let whole: f32 = 2;  // 2.0
        /// let big = 1_000;     // 1000
        /// ```
        Number = "number",
        /// A string literal: text in double quotes, a `&str`.
        ///
        /// Its bytes are kept in the program; the `&str` views them, and `.len` is how many there are. Its escapes are a c string's.
        ///
        /// ```peeper
        /// let name = "Ada";
        /// println("hello", name, name.len);
        /// panic "stop";
        /// ```
        String = "string",
        /// A c string literal: its bytes and a zero byte after them, as a `&cstr`.
        ///
        /// Each escape is one byte: `\n`, `\r`, `\t`, `\0`, `\\`, `\"`, or `\xHH` for the byte with the hex value `HH`.
        ///
        /// ```peeper
        /// let greeting = c"hi\n";
        /// let letters = c"\x41\x42"; // AB
        /// ```
        CString = "c string",
        /// A character literal: one character in single quotes.
        ///
        /// Not supported.
        ///
        /// ```peeper
        /// let letter = 'a';
        /// ```
        Char = "character",
        /// A byte literal: one byte in single quotes, after `b`.
        ///
        /// Not supported.
        ///
        /// ```peeper
        /// let letter = b'a';
        /// ```
        ByteChar = "byte character",
        DocComment = "document comment",


        // Longest text first within each leading character, so the lexer's
        // first match is the right one.
        #[operators]
        ColonColon = "::",
        Colon = ":",
        EqualEqual = "==",
        FatArrow = "=>",
        Assign = "=",
        BangEqual = "!=",
        BangBang = "!!",
        Bang = "!",
        LessEqual = "<=",
        ShiftLeft = "<<",
        Less = "<",
        GreaterEqual = ">=",
        ShiftRight = ">>",
        Greater = ">",
        AndAnd = "&&",
        /// Refers to a value without copying it.
        ///
        /// `&x` borrows `x` to read it, and `&mut x` to change it, while the reference is used. `&T` and `&mut T` are the types of these references; `.*` reads or writes the value through one.
        ///
        /// ```peeper
        /// fn double(n: &mut i32) {
        ///     n.* = n.* * 2;
        /// }
        ///
        /// let mut n = 5;
        /// double(&mut n); // n is 10
        /// ```
        Ampersand = "&",
        OrOr = "||",
        /// Passes the value on its left to the call on its right, as its first argument.
        ///
        /// `x |> f(a)` calls `f(x, a)`. The call must be of a function, not a method.
        ///
        /// Not supported.
        ///
        /// ```peeper
        /// let doubled = 21 |> times(2); // times(21, 2)
        /// ```
        PipeArrow = "|>",
        Pipe = "|",
        QuestionQuestion = "??",
        Question = "?",
        Arrow = "->",
        MinusMinus = "--",
        MinusAssign = "-=",
        Minus = "-",
        PlusPlus = "++",
        PlusAssign = "+=",
        Plus = "+",
        AsteriskAssign = "*=",
        /// Points at a value: `*T` is a pointer type, and `.*` reads through a reference or pointer.
        ///
        /// A `*T` points at a `T`, as `@x` and C functions give. After a reference or pointer, `.*` is the value it refers to: `r.*` reads it, and `r.* = v` writes it through a `&mut` reference or a pointer.
        ///
        /// ```peeper
        /// fn set(p: *i32, value: i32) {
        ///     p.* = value;
        /// }
        ///
        /// let n = 5;
        /// let r = &n;
        /// let copy = r.*; // 5
        /// ```
        Asterisk = "*",
        SlashAssign = "/=",
        Slash = "/",
        PercentAssign = "%=",
        Percent = "%",
        /// Spreads the values on its left into an array literal or a call, makes a parameter take any number of arguments, and ends an array pattern.
        ///
        /// `a...` gives each element of the array `a`, which must hold the literal's element type, and `(0..3)...` each value of the range, as a `for` loop counts it; the parentheses may be left out. Without a length from the array's type, a spread range's ends and step must be known at compile time; with `[N]T` given, a range known only at run time is counted then, and the program stops unless the entries give exactly `N` values.
        ///
        /// A last parameter `values: ...T` is a `&[]T`, and `values: ...mut T` a `&mut []T`. A call `f(1, 2, a...)` passes a slice of a new array of those values, as `f(&[1, 2, a...])` would, so each value moves or copies into it, and a write through `...mut T` reaches that array only. `f(s...)` with a slice passes the slice itself, so writes through it reach what it views, and `f(&mut a...)` lends the array, so writes reach `a`; a slice or a reference spread must then be the only argument for the parameter. `f()` passes an empty slice.
        ///
        /// As the last item of an array or tuple pattern, `...` leaves out the elements or parts not named: `let [first, ...] = a;`.
        ///
        /// ```peeper
        /// let a = [1, 2];
        /// let b = [a..., (5..=7)..., 0]; // [1, 2, 5, 6, 7, 0]
        ///
        /// fn sum(values: ...i32) -> i32 {
        ///     let mut total = 0;
        ///     for value in values {
        ///         total = total + value.*;
        ///     }
        ///     return total;
        /// }
        ///
        /// sum(1, 2, a...); // 6
        /// sum(&b...);      // 21
        /// ```
        Ellipsis = "...",
        /// A range from the left value up to the right one, with it.
        ///
        /// A `for` loop counts each value of it, even the type's largest, and counts down when the left value is larger. `a..=b:step` steps by more than one. In an array literal, `(1..=3)...` spreads those values (`...`). A range is a value of the type `range[T]`, `T` the integer type of its values: it can be kept, passed and returned, and it copies.
        ///
        /// ```peeper
        /// for b in 250u8..=255 {
        ///     print(b); // 250 up to 255
        /// }
        /// ```
        DotDotEqual = "..=",
        /// A range from the left value up to the right one, without it.
        ///
        /// A `for` loop counts each value of it, and counts down when the left value is larger. `a..b:step` steps by more than one. In an array literal, `(0..3)...` spreads those values (`...`). A range is a value of the type `range[T]`, `T` the integer type of its values: it can be kept, passed and returned, and it copies.
        ///
        /// ```peeper
        /// for i in 0..3 {
        ///     print(i); // 0, 1, 2
        /// }
        /// ```
        DotDot = "..",
        /// Reaches into the value on its left.
        ///
        /// `p.x` is the field `x` of the struct `p`, or of the struct a reference `p` refers to; `t.0` is the first part of the tuple `t`; and `a.len` is the length of the array `a`, a `usize`. `r.*` is the value the reference or pointer `r` refers to. Before `{`, as in `.{x = 1}`, it starts a struct literal whose type its place gives. `p.sum()` calls the function `sum` of `p`'s type, with `p` as its `self`.
        ///
        /// ```peeper
        /// let p: Point = .{x = 3, y = 4};
        /// let r = &p;
        /// let a = p.x;              // 3
        /// let b = r.*.y;            // 4
        /// let n = [1, 2].len; // 2
        /// ```
        Dot = ".",
        /// The address of a variable's value, as a pointer.
        ///
        /// `@x` gives a `*T` that points at `x`, which must be a place that can be written. A write through it is a write to `x`.
        ///
        /// ```peeper
        /// let mut x = 1;
        /// let p = @x;
        /// p.* = 7; // x is 7
        /// ```
        At = "@",
        Caret = "^",
        Tilde = "~",
        Comma = ",",
        Hash = "#",
        Semicolon = ";",
        /// Groups, makes a tuple, takes one apart, or writes a tuple type.
        ///
        /// `(a + b) * c` computes `a + b` first. `(1, true)` is a tuple: values, each of its own type, of the tuple type it is given, else of each value's own type. `t.0` is its first part. `let (a, _) = t;` binds each part named, in order, and in a `match` arm each part takes any pattern: `(0, _)`. In a type, `(A, B)` is a tuple of an `A` and a `B`. A `,` after one value or type makes a tuple of one part: `(1,)`, `(A,)`. A tuple copies when every part does.
        ///
        /// ```peeper
        /// let pair = (7, true);  // a (i32, bool)
        /// let typed: (u8, i64) = (1, 2);
        /// let first = pair.0;    // 7
        /// let (n, flag) = pair;
        /// ```
        LeftParen = "(",
        RightParen = ")",
        LeftBrace = "{",
        RightBrace = "}",
        /// Makes an array, indexes one, takes one apart, or writes an array type.
        ///
        /// `[1, 4, 9]` is an array of the values written: of the element type and length it is given, else of the first value's type, as many as are written. `a[i]` is the value at index `i`, counted from 0. An index outside the array stops the program, or is an error when it is a constant. `let [a, _, c] = values;` binds each element named, in order. In a type, `[N]T` is an array of `N` values of type `T`.
        ///
        /// ```peeper
        /// let squares = [1, 4, 9]; // a [3]i32
        /// let bytes: [2]u8 = [1, 2];
        /// let middle = squares[1]; // 4
        /// let [first, _, last] = squares;
        /// ```
        LeftBracket = "[",
        RightBracket = "]",

        // In the order of their text, so the lexer finds the keywords starting
        // with each letter together.
        #[keywords]
        /// Leaves out a value.
        ///
        /// In a pattern, `_` matches any value and binds no name.
        ///
        /// ```peeper
        /// let [first, _, last] = [1, 4, 9];
        /// ```
        Underscore = "_",
        /// Converts a value to another type.
        ///
        /// A conversion that keeps every value, such as `i32` to `i64`, needs no `as`. One that can change the value must be written with `as`: a float to an integer drops the fraction, toward zero.
        ///
        /// ```peeper
        /// let whole = 3.7 as i32; // 3
        /// let wide: i64 = whole;  // no `as` needed
        /// ```
        As = "as",
        /// Leaves the innermost loop at once.
        ///
        /// It is a value of the type `never`, so it fits where a value of any type goes.
        ///
        /// ```peeper
        /// for {
        ///     if done {
        ///         break;
        ///     }
        ///     let next = read() orelse break;
        /// }
        /// ```
        Break = "break",
        /// Names a value known while compiling.
        ///
        /// A constant is declared in a module or in a function body. Its value may use other constants, operators and calls: a call whose arguments are constants runs while compiling, and the program gets only its result.
        ///
        /// ```peeper
        /// const LIMIT = 10 * 2;
        /// const FIB_20 = fib(20);
        /// ```
        Const = "const",
        /// Skips the rest of the loop's block and goes on with the next pass of the innermost loop.
        ///
        /// It is a value of the type `never`, so it fits where a value of any type goes.
        ///
        /// ```peeper
        /// for v in 0..10 {
        ///     if v == 3 {
        ///         continue;
        ///     }
        ///     println(v);
        /// }
        /// for maybe in values {
        ///     total += maybe orelse continue;
        /// }
        /// ```
        Continue = "continue",
        /// Runs its block when the condition of the `if` before it is false. `else if` tests another condition.
        ///
        /// ```peeper
        /// if n > 0 {
        ///     println(1);
        /// } else if n < 0 {
        ///     println(-1);
        /// } else {
        ///     println(0);
        /// }
        /// ```
        Else = "else",
        /// Declares a type whose value is one of its cases.
        ///
        /// A case may carry a payload of a type written after `:`. `Case::(value)` makes a case with a payload, `Case::{ fields }` one whose payload is a struct. Only `match` reads a payload. An enum value moves as a struct does.
        ///
        /// ```peeper
        /// enum Shape {
        ///     Empty,
        ///     Circle: f64,
        /// }
        ///
        /// let s = Shape::Circle::(2.0);
        /// ```
        Enum = "enum",
        /// Declares a function.
        ///
        /// A function takes parameters, each with its type, and gives a result of the type after `->`; without `->` it gives nothing. A function whose name starts with an upper case letter is exported: other modules can call it. `fn Point::name` declares a function of the type `Point`, in `Point`'s module: it is called `Point::name(...)`, or `p.name(...)` when it takes `self`. `fn Box<T>::name` names a generic type's parameters; a call that does not say what `T` is writes it after the type: `Box::<i32>::name(...)`.
        ///
        /// ```peeper
        /// fn add(a: i32, b: i32) -> i32 {
        ///     return a + b;
        /// }
        /// ```
        Fn = "fn",
        /// Repeats its block.
        ///
        /// - `for { }` repeats until `break`.
        /// - `for condition { }` repeats while the condition is true.
        /// - `for v in a..b { }` runs once for each value from `a` up to, but not including, `b`; `a..=b` includes `b`, and `a..b:step` steps by more than one. A range whose start is past its end counts down.
        /// - `for v in array { }` runs once for each element.
        /// - `for i, v in ... { }` also counts the passes, from 0.
        ///
        /// ```peeper
        /// for v in 0..10:2 {
        ///     println(v); // 0, 2, 4, 6, 8
        /// }
        /// ```
        For = "for",
        /// Runs its block when its condition, a `bool`, is true. Parentheses around the condition are allowed but not needed.
        ///
        /// ```peeper
        /// if n > 0 {
        ///     println(n);
        /// }
        /// ```
        If = "if",
        /// Declares an interface: the methods a type must have.
        ///
        /// Not supported.
        ///
        /// ```peeper
        /// iface Shape {
        /// }
        /// ```
        Iface = "iface",
        /// Makes another module's exported names usable here, through the module's name.
        ///
        /// ```peeper
        /// import "app:utils";
        ///
        /// fn main() {
        ///     let sum = utils::Add(1, 2);
        /// }
        /// ```
        Import = "import",
        /// Names what a `for` loop goes over.
        ///
        /// After a function's result type, `in` names the parameters that a returned reference may point into.
        ///
        /// ```peeper
        /// for v in values {
        /// }
        ///
        /// fn slot(holder: &mut Holder) -> &mut i32 in holder
        /// ```
        In = "in",
        /// Tests whether a value is a given enum case.
        ///
        /// It gives a `bool` and leaves the value where it is: the value does not move.
        ///
        /// ```peeper
        /// if shape is Shape::Circle {
        /// }
        /// ```
        Is = "is",
        /// Declares a variable.
        ///
        /// Its type comes from its value, unless written after `:`. Without `mut` it cannot change once it is set. `let x: T;` declares it without a value: its first assignment sets it.
        ///
        /// ```peeper
        /// let count = 0;
        /// let mut total: i64 = 0;
        /// total = total + 1;
        /// ```
        Let = "let",
        /// Picks a block by which case a value is.
        ///
        /// The arms are tried in order. Together they must handle every case, or end with a `_` arm. `Case::(name)` names the payload in its block: the payload moves or copies into it, as `let` would. Matching `&value` or `&mut value` makes each name a reference into the payload instead.
        ///
        /// ```peeper
        /// match shape {
        ///     Shape::Circle::(radius) => {
        ///         println(radius);
        ///     }
        ///     Shape::Empty => {}
        /// }
        /// ```
        Match = "match",
        /// Lets something change.
        ///
        /// `let mut` declares a variable that can be assigned again. `&mut T` is a reference through which the value can be changed.
        ///
        /// ```peeper
        /// let mut n = 0;
        /// n = n + 1;
        /// ```
        Mut = "mut",
        /// The null address: a pointer that points nowhere.
        ///
        /// It takes its pointer type from where it is used.
        ///
        /// ```peeper
        /// let p: rawptr = none;
        /// ```
        None = "none",
        /// Gives what the optional on its left holds, or the value on its right when it is `none`.
        ///
        /// The right side runs only when the left one is `none`. It may leave instead, with `return`, `break`, `continue`, `panic` or a block that ends in one.
        ///
        /// ```peeper
        /// let port = configured orelse 8080;
        /// let at = find(items, wanted) orelse return 0;
        /// let user = lookup(id) orelse {
        ///     println("no such user");
        ///     return;
        /// };
        /// ```
        Orelse = "orelse",
        /// Stops the program.
        ///
        /// It writes `panic:` and the message to the standard error, with where the `panic` is written, and exits with code 101. Code after it does not run. It is a value of the type `never`, so it fits where a value of any type goes.
        ///
        /// ```peeper
        /// if index >= length {
        ///     panic "index out of range";
        /// }
        /// let first = maybe orelse panic "empty";
        /// ```
        Panic = "panic",
        /// Writes its values to the standard output, separated by spaces, with no new line after them.
        ///
        /// ```peeper
        /// print(n, total);
        /// ```
        Print = "print",
        /// Writes its values to the standard output, separated by spaces, then a new line.
        ///
        /// ```peeper
        /// println(n, total);
        /// ```
        Println = "println",
        /// A pointer that does not say what it points to, like C's `void *`.
        ///
        /// Convert it with `as` to a typed pointer before reading through it.
        ///
        /// ```peeper
        /// fn read(p: rawptr) -> i32 {
        ///     let typed = p as *i32;
        ///     return typed.*;
        /// }
        /// ```
        Rawptr = "rawptr",
        /// Ends the function. In a function with a result, it gives the value after it to the caller.
        ///
        /// It is a value of the type `never`, so it fits where a value of any type goes.
        ///
        /// ```peeper
        /// fn square(n: i32) -> i32 {
        ///     return n * n;
        /// }
        ///
        /// fn first(maybe: ?i32) -> i32 {
        ///     let n = maybe orelse return 0;
        ///     return n;
        /// }
        /// ```
        Return = "return",
        /// Declares a type made of named fields.
        ///
        /// A struct literal sets each field.
        ///
        /// ```peeper
        /// struct Point {
        ///     x: i32,
        ///     y: i32,
        /// }
        ///
        /// let origin = Point::{ x = 0, y = 0 };
        /// ```
        Struct = "struct",
        /// Gives another name to a type. The two names stand for the same type.
        ///
        /// ```peeper
        /// type Meters = i64;
        /// ```
        Type = "type",
        /// Marks code the compiler cannot check.
        ///
        /// Following a raw pointer and calling an `extern` function or an `unsafe fn` are allowed only in the statement after `unsafe`, which may be a block. Before `fn`, it declares a function whose callers must keep a promise the compiler cannot check, so a call of it is `unsafe` code too.
        ///
        /// ```peeper
        /// fn Swap(a: *i32, b: *i32) {
        ///     unsafe {
        ///         let kept = a.*;
        ///         a.* = b.*;
        ///         b.* = kept;
        ///     }
        /// }
        /// ```
        Unsafe = "unsafe",
        /// Says what a function's type parameters and `const` values must satisfy.
        ///
        /// Written after the result, before the body: a list of `name: Bound`, each checked when compiling, for each set of types and values the function is called with. A `Bound` that is an interface must be implemented by the type; one that is a function must give `true` when called with the name first, then any arguments written after it. A call for which one does not hold is an error.
        ///
        /// ```peeper
        /// fn Sized(const T: type, const N: usize) -> bool {
        ///     return size_of(T) == N;
        /// }
        ///
        /// fn Total<T>(items: &[]T) -> i32 where T: Shape, T: Sized(8) {
        ///     return items[0].area();
        /// }
        /// ```
        Where = "where",

        // Words with a fixed meaning that are not keywords: values and
        // bindings the language gives, written where a name goes. In the
        // order of their text, as the keywords are.
        #[names]
        /// The `bool` value false.
        ///
        /// ```peeper
        /// let done = false;
        /// ```
        False = "false",
        /// The value a type's function is called on: its first parameter.
        ///
        /// `self` takes the value, `mut self` takes it to change it, `&self` borrows it, and `&mut self` borrows it to change it. Its type is the type the function belongs to, so none is written after it.
        ///
        /// ```peeper
        /// fn Point::sum(&self) -> i32 {
        ///     return self.x + self.y;
        /// }
        /// ```
        SelfValue = "self",
        /// The `bool` value true.
        ///
        /// ```peeper
        /// let done = true;
        /// ```
        True = "true",
    }
}

#[cfg(test)]
mod tests {
    use super::TokenKind;

    #[test]
    fn text() {
        assert_eq!(TokenKind::Fn.text(), "fn");
        assert_eq!(TokenKind::ColonColon.text(), "::");
        assert_eq!(TokenKind::Ident.text(), "identifier");
    }
}

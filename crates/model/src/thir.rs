//! THIR: a function body after checking. Every expression has its type, every
//! name is resolved to the variable or constant it means, implicit conversions
//! are explicit nodes, and constant expressions are folded to their values.
//! Its nodes live in typed arenas, as the syntax tree's do.

use std::fmt::Display;
use std::fmt::Write;

use crate::Callee;
use crate::entries::EntryKind;
use crate::program;
use crate::program::ImportId;
use crate::semantic_types::CheckedConstant;
use crate::semantic_types::ImplementationId;
use crate::semantic_types::Naming;
use crate::semantic_types::Type;
use crate::semantic_types::TypeId;
use crate::semantic_types::Types;
use crate::semantic_types::value_text;
use arena::Arena;
use arena::Id;
use arena::List;
use arena::Lists;
use arena::Node;
use arena::nodes;
use ids::DefId;
use mir::constant;
use source::Span;
use tree::operators::BinaryOp;
use tree::operators::UnaryOp;

nodes! {
    Body;
    Expr => exprs,
    Stmt => stmts,
    Block => blocks,
    Variable => variables,
    FieldValue => children.field_values,
}

/// One function's checked body. The function's parameters are its first
/// variables, in order.
#[derive(Default)]
pub struct Body {
    pub exprs: Arena<Expr>,
    pub stmts: Arena<Stmt>,
    /// Each block, with its span, braces included: the scope of the names it
    /// declares. The first is the function's, which also holds the parameters;
    /// a block comes before the blocks inside it.
    pub blocks: Arena<Block>,
    pub variables: Arena<Variable>, // with the span of each name
    /// Each `const` of the body, with the span of its name. Uses of it are
    /// folded.
    pub constants: Arena<LocalConstant>,
    pub children: Children,
    /// Checking it reported an error, or it holds an invalid expression
    /// whose error another body's check reported: later phases would only
    /// find what follows from that, so it is not lowered.
    pub has_errors: bool,
}

/// How a node holds several others: storage reached only through the node
/// that holds it, never by an id from elsewhere.
#[derive(Default)]
pub struct Children {
    pub field_values: Arena<FieldValue>, // with the span of each field's name
    pub lists: Lists,
}

/// What a name stands for: first where it is declared, then its kind. A
/// module's scope holds the declared ones but `Local`; a body adds its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Symbol {
    /// An imported module, by the import that declares the name.
    Module(ImportId),
    /// A function or method.
    Function(DefId),
    /// A `const` declared at module scope. One declared in a body is
    /// `Local::Constant`.
    Constant(DefId),
    /// a struct, enum, interface or type alias
    Type(DefId),
    /// A name declared in a body.
    Local(Local),
    /// A built-in type, such as `i32`, which no declaration hides.
    Builtin(TypeId),
    /// The case at `place`, in declaration order, of the enum declaration
    /// `owner`: `Shape::Circle`.
    Case { owner: DefId, place: u32 },
    /// A type parameter, `<T>` or `const T: type`, of the function being
    /// checked: the type its copy is given, invalid in the function's own
    /// check, and its name where declared. No type's name is one
    /// (`Checker::report_type_named_parameters`).
    TypeArgument { ty: TypeId, declared: Span },
}

impl Symbol {
    /// What the declaration `definition` of `modules` stands for by its name.
    pub fn declared(modules: &[program::Module], definition: DefId) -> Symbol {
        match program::entry(modules, definition).kind {
            EntryKind::Function(_) => Symbol::Function(definition),
            EntryKind::Constant => Symbol::Constant(definition),
            EntryKind::Struct { .. }
            | EntryKind::Interface { .. }
            | EntryKind::Enum { .. }
            | EntryKind::Alias => Symbol::Type(definition),
        }
    }
}

/// A name declared in a body, by its kind: checked in place with the
/// body, never asked for on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Local {
    /// A parameter or `let`: it holds a value at run time.
    Variable(Id<Variable>),
    /// A `const`, folded where it is used.
    Constant(Id<LocalConstant>),
}

/// A parameter or a `let` binding, or one the checker makes.
#[derive(Clone, Debug)]
pub struct Variable {
    pub ty: TypeId,
    pub mutable: bool,
    /// Set where declared; false for `let x: T;`, whose first assignment
    /// sets it, even without `mut`.
    pub initialized: bool,
    /// The block it is declared in, whose end ends its name's scope; the
    /// function's block for a parameter.
    pub scope: Id<Block>,
    /// Where its name starts to be visible: the end of the statement that
    /// declares it, or its block's start for a parameter or a loop's
    /// variable. `None` for a name that is never visible: one the scope
    /// refused, one of a statement cut short, or none at all (no `name`).
    pub visible_from: Option<u32>,
    /// The name it is declared with; `None` for one the checker made, whose
    /// span is the code it was made for (a `for` loop's array or counter, a
    /// temporary's value), not a name.
    pub name: Option<Box<str>>,
}

/// A `const` statement or a `const` parameter of a body.
pub struct LocalConstant {
    /// As the check knows it; `None` when its value had an error.
    pub value: Option<CheckedConstant>,
    /// As a variable's (`Variable::scope`).
    pub scope: Id<Block>,
    /// As a variable's (`Variable::visible_from`).
    pub visible_from: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub ty: TypeId,
    pub kind: ExprKind,
}

impl Expr {
    /// An expression whose error was already reported.
    pub const INVALID: Expr = Expr {
        ty: TypeId::INVALID,
        kind: ExprKind::Invalid,
    };

    /// A value each copy computes its own way (`ExprKind::Undecided`), of a
    /// type each copy decides.
    pub const UNDECIDED: Expr = Expr {
        ty: TypeId::UNDECIDED,
        kind: ExprKind::Undecided,
    };
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    /// A value known at compile time: a literal, a constant, or an operation
    /// on them, folded.
    Constant(constant::Value),
    Variable(Id<Variable>),
    Binary {
        op: BinaryOp,
        left: Id<Expr>,
        right: Id<Expr>,
    },
    Unary {
        op: UnaryOp,
        value: Id<Expr>,
    },
    /// A call of a module's function, or of an interface reference's
    /// method; calls are never folded.
    Call {
        callee: Callee,
        signature: TypeId, // the callee's type; a method's as the interface declares it
        arguments: List<Expr>,
    },
    /// The number or `bool` converted to the type `ty`, without `as` or with
    /// it, or a value of type `never`, which fits any (`Types::conversion`).
    Convert(Id<Expr>),
    /// A value of the struct or tuple type `ty`, each field (a tuple's part)
    /// set once, in the order written, which is the order the values are
    /// computed in.
    RecordLiteral(List<FieldValue>),
    /// A value of the array type `ty` from its parts, in order, which give
    /// exactly its length of elements: a part of the element type is one
    /// element, and any other a spread, an array or a slice of elements or
    /// a range of them, giving each element or value, as `Stmt::ForRange`
    /// counts a range's.
    ArrayLiteral(List<Expr>),
    /// The field at `index`, in declaration order, of a struct value; the
    /// part at `index` of a tuple; of a `&str`, its bytes' address (0) or
    /// its length (1).
    Field {
        value: Id<Expr>,
        index: u32,
    },
    /// A value of the enum type `ty` whose case is the one at `case`, in
    /// declaration order, with `payload` when the case has one.
    Variant {
        case: u32,
        payload: Option<Id<Expr>>,
    },
    /// Whether the enum value `value`, a place, is of the case at `case`: a
    /// `bool`, read without moving the value.
    IsCase {
        value: Id<Expr>,
        case: u32,
    },
    /// The part at `place` of `value`, a place, read by a pattern: a
    /// struct's field, a tuple's part, an array's element, or the payload of the enum case
    /// at `place` when the checker has found `value` to be of that case. Itself a place, read
    /// without moving it: what holds the pattern moves the whole value once
    /// the pattern's names are set, as no value is left with a part moved.
    Part {
        value: Id<Expr>,
        place: u64,
    },
    /// `value orelse fallback`: `holds`, a `bool` computed first, then
    /// `value` when it is true, or else `fallback`, a value of `ty`.
    OrElse {
        holds: Id<Expr>,
        value: Id<Expr>,
        fallback: Id<Expr>,
    },
    /// `array.len`, a `usize`. For a slice, its length, read when the
    /// program runs. For an array, or a reference or raw pointer to one, only
    /// where computing `array` runs something (a call, a run-time index, a
    /// literal's parts): the array is computed, never read, and the value is
    /// its type's length. Otherwise an array's `.len` is a `Constant`.
    Length(Id<Expr>),
    /// The element of the array, a place, or of the slice at the index, an
    /// integer; outside the array or slice, the program fails. A slice's
    /// elements are behind it, as a reference's target: lowering adds that
    /// step, which THIR does not write.
    Index {
        array: Id<Expr>,
        index: Id<Expr>,
    },
    /// What the reference, a place, refers to: `r.*`, and the implicit step
    /// of `r.x` and `r[i]`.
    Dereference(Id<Expr>),
    /// `&place` or `&mut place`, as its reference or slice type says, and a
    /// `&mut` or `&mut []` variable passed to a call (lent again, not moved);
    /// the place is a `Variable`, a `Temporary`, a `Dereference`, or a `Field`
    /// or `Index` of a place. As a slice, the place is an array, whose elements it views,
    /// or a slice, whose elements it lends again.
    Borrow(Id<Expr>),
    /// `@place`: the place's address as a raw pointer, which no loan
    /// follows; the place is as a `Borrow`'s.
    Address(Id<Expr>),
    /// The reference to a value as the interface reference `ty`, with its
    /// type's functions that are the interface's methods.
    ToInterface {
        reference: Id<Expr>,
        implementation: ImplementationId,
    },
    /// `value`, stored into the hidden `variable` where it is computed, so
    /// a place starts there: a value not in a variable (a call's result, a
    /// literal) that is lent, indexed or gone through. The variable ends
    /// with the statement, or with `kept_by`, the variable a `let` declares
    /// or an assignment sets with a value computed with it
    /// (`Body::keep_temporaries`).
    Temporary {
        variable: Id<Variable>,
        value: Id<Expr>,
        kept_by: Option<Id<Variable>>,
    },
    /// `&array[start..end]`, `&mut` as the slice type `ty` says, or `..=`
    /// when `inclusive`: a slice of the elements of the array, a place as a
    /// `Borrow`'s, from `start`, or 0 when not written, up to `end`, or its
    /// length. The ends are integers of one type; outside the array or out
    /// of order, the program fails.
    Slice {
        array: Id<Expr>,
        start: Option<Id<Expr>>,
        end: Option<Id<Expr>>,
        inclusive: bool,
    },
    /// `start..end`, or `..=` when `inclusive`, a value of the type
    /// `range[T]` (`ty`): integers from `start` toward `end`, `step` apart,
    /// up or down as `start <= end`. The ends are `T`s, the step is of the
    /// range type's step type (1 when not written); a step of zero stops
    /// the program when the range is made, so a range value's step is
    /// never zero.
    Range {
        start: Id<Expr>,
        end: Id<Expr>,
        step: Id<Expr>,
        inclusive: bool,
    },
    /// The statements of the block, run where the expression is computed;
    /// it gives no value: `ty` is `never` when its last statement leaves,
    /// else `void`.
    Block(Id<Block>),
    /// `return` or `return value`, of type `never`, as the rest below.
    Return(Option<Id<Expr>>),
    /// `panic message`: the message is a constant `Value::Bytes`.
    Panic(Id<Expr>),
    /// Leaves the innermost loop.
    Break,
    /// Starts the innermost loop's next pass.
    Continue,
    /// A value each copy computes its own way, in a generic declaration's
    /// own check, which never runs: an operation whose meaning depends on an
    /// open type (`Types::is_open`), as `t[0]` of a `t: T`, or a call that
    /// runs at compile time given one. Its type is what is known of it,
    /// else `Type::Undecided`.
    Undecided,
    /// After an error, reported.
    Invalid,
}

/// `name = value` in a struct literal, the field by its index in declaration
/// order, or a tuple literal's part by its place.
#[derive(Clone, Copy, Debug)]
pub struct FieldValue {
    pub index: u32,
    pub value: Id<Expr>,
}

#[derive(Clone, Copy, Debug)]
pub enum Stmt {
    /// `let`; without a value, the variable is set later
    Let {
        variable: Id<Variable>,
        value: Option<Id<Expr>>,
    },
    /// Assignment to a place. With `op`, read the place after evaluating `value`.
    Assign {
        target: Id<Expr>,
        op: Option<BinaryOp>,
        value: Id<Expr>,
    },
    Expression(Id<Expr>),
    /// the else is a `Block` or an `If`
    If {
        condition: Id<Expr>,
        then: Id<Block>,
        otherwise: Option<Id<Stmt>>,
    },
    Block(Id<Block>),
    /// `for { }`, or `for condition { }`, which ends when the condition is
    /// false before a pass.
    Loop {
        condition: Option<Id<Expr>>,
        body: Id<Block>,
    },
    /// `for index, value in range { }`: `value`, declared in `body`, is
    /// each integer of the range value `range` (`ExprKind::Range`), with
    /// `end` when the range includes it; `index` counts the passes from 0.
    /// The range is computed once, before the first pass. `for start..end
    /// { }` has no `value`.
    ForRange {
        index: Option<Id<Variable>>,
        value: Option<Id<Variable>>,
        range: Id<Expr>,
        body: Id<Block>,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Block {
    pub parent: Option<Id<Block>>, // the block it is in; `None` for the function's
    pub statements: List<Stmt>,
}

impl Body {
    /// Empties it for another function's body, keeping the memory.
    pub fn clear(&mut self) {
        // Named in full, so a new field cannot be missed.
        let Body {
            exprs,
            stmts,
            blocks,
            variables,
            constants,
            children: Children {
                field_values,
                lists,
            },
            has_errors,
        } = self;
        exprs.clear();
        stmts.clear();
        blocks.clear();
        variables.clear();
        field_values.clear();
        constants.clear();
        lists.clear();
        *has_errors = false;
    }

    /// Adds `node` with `span` to its arena.
    pub fn add<T: Node<Container = Body>>(&mut self, node: T, span: Span) -> Id<T> {
        T::arena(self).push(node, span)
    }

    /// A known value or a field/index read from one, without computing a place.
    /// A temporary, dereference or runtime index needs ordinary lowering.
    pub fn constant_value<'a>(
        &'a self,
        kind: &'a ExprKind,
        types: &Types,
    ) -> Option<&'a constant::Value> {
        fn project<'a>(
            body: &'a Body,
            kind: &'a ExprKind,
            types: &Types,
            depth: usize,
        ) -> Option<&'a constant::Value> {
            let (base, index) = match kind {
                ExprKind::Constant(value) => return Some(value),
                ExprKind::Field { value, index } => (*value, *index as usize),
                ExprKind::Index { array, index } => {
                    let Expr { ty, kind } = &body.exprs[*index];
                    let (
                        ExprKind::Constant(constant::Value::Integer(value)),
                        Type::Integer(integer),
                    ) = (kind, &types[*ty])
                    else {
                        return None;
                    };
                    let index = bigint::to_u64(integer.bits, integer.signed, value)?;
                    (*array, usize::try_from(index).ok()?)
                }
                _ => return None,
            };
            let constant::Value::Aggregate(parts) =
                project(body, &body.exprs[base].kind, types, depth.checked_sub(1)?)?
            else {
                return None;
            };
            parts.get(index)
        }

        // A longer place cannot be read entirely from a constant payload.
        project(self, kind, types, constant::MAX_AGGREGATE_DEPTH)
    }

    /// Whether computing `expression` calls a function, which could change
    /// a value read before it; a block's statements are not looked into,
    /// so it counts as one that does.
    pub fn has_call(&self, expression: Id<Expr>) -> bool {
        // A list, not recursion: `a[0][0]...` nests as deep as it is written.
        // `pending` stays empty, so unallocated, for one with no parts.
        let mut part = expression;
        let mut pending = Vec::new();
        loop {
            let kind = &self.exprs[part].kind;
            if matches!(kind, ExprKind::Call { .. } | ExprKind::Block(_)) {
                return true;
            }
            self.any_part(kind, |inner| {
                pending.push(inner);
                false
            });
            match pending.pop() {
                Some(next) => part = next,
                None => return false,
            }
        }
    }

    /// The captures and temporaries reachable from a checked const expression,
    /// each sorted and deduplicated. An open check can exclude conditional
    /// operands; lowering needs both branches. Arena order cannot identify
    /// the slots: checking other arguments can allocate slots in between.
    pub fn expression_variables(
        &self,
        kind: &ExprKind,
        include_conditional: bool,
    ) -> (Vec<Id<Variable>>, Vec<Id<Variable>>) {
        let mut pending = Vec::new();
        let mut captures = Vec::new();
        let mut temporaries = Vec::new();
        let mut kind = kind;
        loop {
            match *kind {
                ExprKind::Variable(variable) => captures.push(variable),
                ExprKind::Temporary { variable, .. } => temporaries.push(variable),
                _ => {}
            }
            // Const checking has already folded a known left operand that
            // skips the right. A surviving known left requires the right.
            if !include_conditional
                && let ExprKind::Binary {
                    op: BinaryOp::LogicalAnd | BinaryOp::LogicalOr,
                    left,
                    ..
                } = *kind
                && !matches!(
                    self.exprs[left].kind,
                    ExprKind::Constant(constant::Value::Bool(_))
                )
            {
                pending.push(left);
            } else {
                self.any_part(kind, |part| {
                    pending.push(part);
                    false
                });
            }
            let Some(next) = pending.pop() else { break };
            kind = &self.exprs[next].kind;
        }
        temporaries.sort_unstable();
        temporaries.dedup();
        captures.sort_unstable();
        captures.dedup();
        captures.retain(|id| temporaries.binary_search(id).is_err());
        (captures, temporaries)
    }

    /// Whether `kind` or a part of it is one each copy computes
    /// (`ExprKind::Undecided`), as `size_of(T) + 1` in a generic body.
    pub fn holds_undecided(&self, kind: &ExprKind) -> bool {
        matches!(kind, ExprKind::Undecided)
            || self.any_part(kind, |part| self.holds_undecided(&self.exprs[part].kind))
    }

    /// Keeps every temporary made in computing `value`, the value a `let` or
    /// an assignment gives the variable `kept_by`, as long as `kept_by`: so
    /// what `kept_by` may hold a loan on lasts as long as it does.
    pub fn keep_temporaries(&mut self, value: Id<Expr>, kept_by: Id<Variable>) {
        // A list, not recursion: `id(id(...))` nests as deep as it is written.
        let mut parts = vec![value];
        while let Some(part) = parts.pop() {
            if let ExprKind::Temporary { kept_by: kept, .. } = &mut self.exprs[part].kind {
                *kept = Some(kept_by);
            }
            self.any_part(&self.exprs[part].kind, |inner| {
                parts.push(inner);
                false
            });
        }
    }

    /// Whether `test` holds for an expression directly inside `kind`, tried
    /// in the order they are computed.
    fn any_part(&self, kind: &ExprKind, mut test: impl FnMut(Id<Expr>) -> bool) -> bool {
        match *kind {
            // A block's statements are not directly inside it.
            ExprKind::Constant(_)
            | ExprKind::Variable(_)
            | ExprKind::Block(_)
            | ExprKind::Break
            | ExprKind::Continue
            | ExprKind::Undecided
            | ExprKind::Invalid => false,
            ExprKind::Return(value) => value.is_some_and(test),
            ExprKind::Binary { left, right, .. }
            | ExprKind::Index {
                array: left,
                index: right,
            } => test(left) || test(right),
            ExprKind::OrElse {
                holds,
                value,
                fallback,
            } => test(holds) || test(value) || test(fallback),
            ExprKind::Unary { value, .. }
            | ExprKind::Convert(value)
            | ExprKind::Field { value, .. }
            | ExprKind::IsCase { value, .. }
            | ExprKind::Part { value, .. }
            | ExprKind::Length(value)
            | ExprKind::Panic(value)
            | ExprKind::Dereference(value)
            | ExprKind::Borrow(value)
            | ExprKind::Address(value)
            | ExprKind::ToInterface {
                reference: value, ..
            }
            | ExprKind::Temporary { value, .. } => test(value),
            ExprKind::Variant { payload, .. } => payload.is_some_and(test),
            ExprKind::Range {
                start, end, step, ..
            } => test(start) || test(end) || test(step),
            ExprKind::Slice {
                array, start, end, ..
            } => test(array) || [start, end].into_iter().flatten().any(test),
            ExprKind::RecordLiteral(fields) => (self.children.lists.items(fields))
                .any(|field| test(self.children.field_values[field].value)),
            ExprKind::Call {
                arguments: parts, ..
            }
            | ExprKind::ArrayLiteral(parts) => (self.children.lists.items(parts)).any(test),
        }
    }

    /// Where the body declares `local`: its name.
    pub fn declared_at(&self, local: Local) -> Span {
        match local {
            Local::Variable(variable) => self.variables.span(variable),
            Local::Constant(constant) => self.constants.span(constant),
        }
    }

    /// The body as text, one statement per line, for `peeper -dump`.
    /// `name_of` gives a declaration's or type parameter's name. A
    /// variable shows as its name and index (`x.2`), a constant other than a
    /// `bool` with its type (`1:i32`), an operation in parentheses, and a
    /// field by its index (`p.0[1]`, `Point.{ [1] = 2:i32 }`).
    pub fn text<N: Display>(&self, types: &Types, name_of: impl Fn(Naming) -> N + Copy) -> String {
        let mut printer = Printer {
            body: self,
            types,
            name_of,
            out: String::new(),
        };
        printer.write_statements(self.blocks[Id::from_index(0)].statements, 1);
        printer.out
    }
}

/// What `Body::text` writes with.
struct Printer<'b, F> {
    body: &'b Body,
    types: &'b Types,
    name_of: F,
    out: String,
}

impl<N: Display, F: Fn(Naming) -> N + Copy> Printer<'_, F> {
    /// Each of `statements` on its own line, `depth` levels in.
    fn write_statements(&mut self, statements: List<Stmt>, depth: usize) {
        for statement in self.body.children.lists.items(statements) {
            for _ in 0..depth {
                self.out.push_str("    ");
            }
            self.write_statement(statement, depth);
            self.out.push('\n');
        }
    }

    /// `statement` without its indent and line end; a block's lines are
    /// `depth + 1` levels in.
    fn write_statement(&mut self, statement: Id<Stmt>, depth: usize) {
        match self.body.stmts[statement] {
            Stmt::Let { variable, value } => {
                let mutable = self.body.variables[variable].mutable;
                self.out.push_str(if mutable { "let mut " } else { "let " });
                self.write_variable(variable);
                if let Some(value) = value {
                    self.out.push_str(" = ");
                    self.write_expr(value);
                }
            }
            Stmt::Assign { target, op, value } => {
                self.write_expr(target);
                self.out.push(' ');
                if let Some(op) = op {
                    self.out.push_str(op.symbol());
                }
                self.out.push_str("= ");
                self.write_expr(value);
            }
            Stmt::Expression(value) => match self.body.exprs[value].kind {
                // Its lines are indented as a block statement's.
                ExprKind::Block(block) => {
                    self.write_block(self.body.blocks[block].statements, depth);
                }
                _ => self.write_expr(value),
            },
            Stmt::If {
                condition,
                then,
                otherwise,
            } => {
                self.out.push_str("if ");
                self.write_expr(condition);
                self.out.push(' ');
                self.write_block(self.body.blocks[then].statements, depth);
                if let Some(otherwise) = otherwise {
                    self.out.push_str(" else ");
                    self.write_statement(otherwise, depth);
                }
            }
            Stmt::Block(block) => self.write_block(self.body.blocks[block].statements, depth),
            Stmt::Loop { condition, body } => {
                self.out.push_str("for ");
                if let Some(condition) = condition {
                    self.write_expr(condition);
                    self.out.push(' ');
                }
                self.write_block(self.body.blocks[body].statements, depth);
            }
            Stmt::ForRange {
                index,
                value,
                range,
                body,
            } => {
                self.out.push_str("for ");
                if let Some(index) = index {
                    self.write_variable(index);
                    self.out.push_str(", ");
                }
                if let Some(value) = value {
                    self.write_variable(value);
                    self.out.push_str(" in ");
                }
                self.write_expr(range);
                self.out.push(' ');
                self.write_block(self.body.blocks[body].statements, depth);
            }
        }
    }

    /// `{`, the statements one level in, and `}` at `depth`.
    fn write_block(&mut self, statements: List<Stmt>, depth: usize) {
        self.out.push_str("{\n");
        self.write_statements(statements, depth + 1);
        for _ in 0..depth {
            self.out.push_str("    ");
        }
        self.out.push('}');
    }

    fn write_variable(&mut self, variable: Id<Variable>) {
        let name = self.body.variables[variable].name.as_deref().unwrap_or("_");
        _ = write!(self.out, "{name}.{}", variable.index());
    }

    /// `exprs`, separated by commas.
    fn write_exprs(&mut self, exprs: List<Expr>) {
        for (index, expr) in self.body.children.lists.items(exprs).enumerate() {
            if index > 0 {
                self.out.push_str(", ");
            }
            self.write_expr(expr);
        }
    }

    fn write_expr(&mut self, expr: Id<Expr>) {
        let Expr { ty, kind } = &self.body.exprs[expr];
        match kind {
            ExprKind::Constant(value) => {
                _ = write!(self.out, "{}", value_text(value, &self.types[*ty]));
                if !matches!(value, constant::Value::Bool(_) | constant::Value::Bytes(_)) {
                    _ = write!(self.out, ":{}", self.types.text(*ty, self.name_of));
                }
            }
            ExprKind::Variable(variable) => self.write_variable(*variable),
            ExprKind::Binary { op, left, right } => {
                self.out.push('(');
                self.write_expr(*left);
                _ = write!(self.out, " {op:?} ");
                self.write_expr(*right);
                self.out.push(')');
            }
            ExprKind::Unary { op, value } => {
                _ = write!(self.out, "({op:?} ");
                self.write_expr(*value);
                self.out.push(')');
            }
            ExprKind::Convert(value) => {
                self.out.push_str("convert(");
                self.write_expr(*value);
                _ = write!(self.out, "):{}", self.types.text(*ty, self.name_of));
            }
            ExprKind::Call {
                callee, arguments, ..
            } => {
                match callee {
                    Callee::Function(function) => {
                        let name =
                            (self.name_of)(Naming::Declaration(function.definition)).to_string();
                        let copy = self.types.copy_text(name, function.arguments, self.name_of);
                        _ = write!(self.out, "call {copy}(");
                    }
                    Callee::Method(slot) => _ = write!(self.out, "call method {slot}("),
                }
                self.write_exprs(*arguments);
                _ = write!(self.out, "):{}", self.types.text(*ty, self.name_of));
            }
            ExprKind::RecordLiteral(fields) => {
                _ = write!(self.out, "{}.{{", self.types.text(*ty, self.name_of));
                for (position, field) in self.body.children.lists.items(*fields).enumerate() {
                    let FieldValue { index, value } = self.body.children.field_values[field];
                    let separator = if position > 0 { ", " } else { " " };
                    _ = write!(self.out, "{separator}[{index}] = ");
                    self.write_expr(value);
                }
                self.out.push_str(" }");
            }
            ExprKind::ArrayLiteral(parts) => {
                _ = write!(self.out, "{}{{", self.types.text(*ty, self.name_of));
                let Type::Array { element, .. } = self.types[*ty] else {
                    unreachable!("an array literal makes an array")
                };
                for (index, part) in self.body.children.lists.items(*parts).enumerate() {
                    self.out.push_str(if index > 0 { ", " } else { " " });
                    if self.types.same(self.body.exprs[part].ty, element) {
                        self.write_expr(part);
                    } else {
                        self.out.push('(');
                        self.write_expr(part);
                        self.out.push_str(")...");
                    }
                }
                self.out.push_str(" }");
            }
            ExprKind::Field { value, index } => {
                self.write_expr(*value);
                _ = write!(self.out, "[{index}]");
            }
            ExprKind::Length(array) => {
                self.write_expr(*array);
                self.out.push_str(".len");
            }
            ExprKind::Index { array, index } => {
                self.write_expr(*array);
                self.out.push_str("[at ");
                self.write_expr(*index);
                self.out.push(']');
            }
            ExprKind::Dereference(reference) => {
                self.write_expr(*reference);
                self.out.push_str(".*");
            }
            ExprKind::Variant { case, payload } => {
                _ = write!(self.out, "{}::[{case}]", self.types.text(*ty, self.name_of));
                if let Some(payload) = payload {
                    self.out.push_str("::(");
                    self.write_expr(*payload);
                    self.out.push(')');
                }
            }
            ExprKind::IsCase { value, case } => {
                self.out.push('(');
                self.write_expr(*value);
                _ = write!(self.out, " is [{case}])");
            }
            ExprKind::Part { value, place } => {
                self.write_expr(*value);
                _ = write!(self.out, ".[{place}]");
            }
            ExprKind::OrElse {
                holds,
                value,
                fallback,
            } => {
                self.out.push('(');
                self.write_expr(*holds);
                self.out.push_str(" then ");
                self.write_expr(*value);
                self.out.push_str(" orelse ");
                self.write_expr(*fallback);
                self.out.push(')');
            }
            ExprKind::Borrow(place) => {
                let mutable = self.types[*ty].borrows() == Some(true);
                self.out.push_str(if mutable { "&mut " } else { "&" });
                self.write_expr(*place);
            }
            ExprKind::Address(place) => {
                self.out.push('@');
                self.write_expr(*place);
            }
            ExprKind::ToInterface {
                reference,
                implementation,
            } => {
                self.out.push_str("interface(");
                self.write_expr(*reference);
                for &method in self.types.implementation(*implementation) {
                    let name = (self.name_of)(Naming::Declaration(method.definition)).to_string();
                    let copy = self.types.copy_text(name, method.arguments, self.name_of);
                    _ = write!(self.out, ", {copy}");
                }
                _ = write!(self.out, "):{}", self.types.text(*ty, self.name_of));
            }
            ExprKind::Temporary {
                variable,
                value,
                kept_by,
            } => {
                self.out
                    .push_str(if kept_by.is_some() { "(kept " } else { "(" });
                self.write_variable(*variable);
                self.out.push_str(" = ");
                self.write_expr(*value);
                self.out.push(')');
            }
            ExprKind::Slice {
                array,
                start,
                end,
                inclusive,
            } => {
                let mutable = self.types[*ty].borrows() == Some(true);
                self.out.push_str(if mutable { "&mut " } else { "&" });
                self.write_expr(*array);
                self.out.push('[');
                if let Some(start) = start {
                    self.write_expr(*start);
                }
                self.out.push_str(if *inclusive { "..=" } else { ".." });
                if let Some(end) = end {
                    self.write_expr(*end);
                }
                self.out.push(']');
            }
            ExprKind::Range {
                start,
                end,
                step,
                inclusive,
            } => {
                self.write_expr(*start);
                self.out.push_str(if *inclusive { "..=" } else { ".." });
                self.write_expr(*end);
                self.out.push_str(" by ");
                self.write_expr(*step);
            }
            // On one line where a value goes, as in an `orelse` fallback.
            ExprKind::Block(block) => {
                self.out.push('{');
                let statements = self.body.blocks[*block].statements;
                for statement in self.body.children.lists.items(statements) {
                    self.out.push(' ');
                    self.write_statement(statement, 0);
                    self.out.push(';');
                }
                self.out.push_str(" }");
            }
            ExprKind::Return(value) => {
                self.out.push_str("return");
                if let Some(value) = value {
                    self.out.push(' ');
                    self.write_expr(*value);
                }
            }
            ExprKind::Panic(message) => {
                self.out.push_str("panic ");
                self.write_expr(*message);
            }
            ExprKind::Break => self.out.push_str("break"),
            ExprKind::Continue => self.out.push_str("continue"),
            ExprKind::Undecided => self.out.push_str("undecided"),
            ExprKind::Invalid => self.out.push_str("invalid"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_const_slot_walk_distinguishes_conditional_and_required_operands() {
        let mut body = Body::default();
        let span = Span::at(0);
        let capture = body.add(
            Variable {
                ty: TypeId::BOOL,
                mutable: false,
                initialized: true,
                scope: Id::from_index(0),
                visible_from: None,
                name: Some("b".into()),
            },
            span,
        );
        let left = body.add(
            Expr {
                ty: TypeId::BOOL,
                kind: ExprKind::Undecided,
            },
            span,
        );
        let right = body.add(
            Expr {
                ty: TypeId::BOOL,
                kind: ExprKind::Variable(capture),
            },
            span,
        );
        for (op, continues) in [(BinaryOp::LogicalAnd, true), (BinaryOp::LogicalOr, false)] {
            let kind = ExprKind::Binary { op, left, right };
            body.exprs[left].kind = ExprKind::Undecided;
            assert!(body.expression_variables(&kind, false).0.is_empty());
            assert_eq!(body.expression_variables(&kind, true).0, [capture]);
            body.exprs[left].kind = ExprKind::Constant(constant::Value::Bool(continues));
            assert_eq!(body.expression_variables(&kind, false).0, [capture]);
        }
    }
}

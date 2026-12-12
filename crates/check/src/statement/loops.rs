//! Checking `for` loops: over a range, an array or a slice, with their
//! loop variables and bodies.

use std::num::NonZeroU32;

use arena::Id;
use arena::List;
use bigint::Limbs;
use diagnostics::Diagnostic;
use mir::constant;
use model::semantic_types::Type;
use model::semantic_types::TypeId;
use model::thir::Block;
use model::thir::Expr;
use model::thir::ExprKind;
use model::thir::Local;
use model::thir::Stmt;
use model::thir::Variable;
use source::Span;
use tree::ast;
use tree::ast::Ident;

use crate::base::builder;

impl builder::ThirBuilder<'_, '_, '_> {
    /// `close_block` for a loop's `body`, in which `break` and `continue`
    /// are allowed.
    pub(super) fn check_loop_body(
        &mut self,
        body: Id<ast::Block>,
        enclosing: (Id<Block>, usize),
        first: &[Id<Stmt>],
    ) -> Id<Block> {
        self.leave_targets.push(builder::LeaveTarget::Loop);
        let body = self.close_block(body, enclosing, first);
        self.leave_targets.pop();
        body
    }

    /// The variable `name` of the current block, visible from
    /// `visible_from`, which a statement the checker writes there sets: a
    /// loop's variable, set each pass, or a name a pattern gives.
    pub(crate) fn declare_block_variable(
        &mut self,
        ty: TypeId,
        name: Ident,
        visible_from: u32,
    ) -> Id<Variable> {
        let variable = self.body.add(
            Variable {
                ty,
                mutable: false,
                initialized: true,
                scope: self.block,
                visible_from: None,
                name: Some(name.text(&self.checker.module().ast.file).into()),
            },
            name.span,
        );
        self.declare(name, Local::Variable(variable), Some(visible_from));
        variable
    }

    /// `for value in range { body }` or `for index, value in range`, or
    /// `for start..end { body }` without a `value`, over the checked
    /// `range`, a `range[T]` (invalid after an error): `value` is a `T`.
    pub(super) fn check_for_range(
        &mut self,
        index: Option<Ident>,
        value: Option<Ident>,
        range: Id<Expr>,
        body: Id<ast::Block>,
    ) -> Stmt {
        let ty = self.body.exprs[range].ty;
        let element = match self.checker.tables.types[ty] {
            Type::Range { element, .. } => element,
            _ if self.checker.tables.types.is_open(ty) => TypeId::UNDECIDED,
            _ => TypeId::INVALID,
        };
        let enclosing = self.open_block(body);
        let start = self.body.blocks.span(self.block).start;
        let index = index.map(|index| {
            let usize = self.checker.tables.types.usize;
            self.declare_block_variable(usize, index, start)
        });
        let value = value.map(|value| self.declare_block_variable(element, value, start));
        let body = self.check_loop_body(body, enclosing, &[]);
        Stmt::ForRange {
            index,
            value,
            range,
            body,
        }
    }

    /// `for value in items { body }` or `for index, value in items`, over an
    /// array, a reference to one or a slice, computed once before the first
    /// pass. Written as the code that runs it, a block of
    ///
    /// ```text
    /// let items = <iterable>; // unnamed; ends after the loop
    /// for index in 0..N { let value = items[index]; body }
    /// ```
    ///
    /// where `N` is the array's length or `items.len`, and `value` is a copy
    /// of the element, which must copy, or `&items.*[index]` or
    /// `&mut items.*[index]` when `items` is a `&` or `&mut` reference
    /// (`&items[index]` or `&mut items[index]` for a slice), which keeps the
    /// elements borrowed for the whole loop. A `&mut []` variable is lent
    /// again, so it is usable after the loop. Without `index`, the counter
    /// is unnamed.
    pub(super) fn check_for_array(
        &mut self,
        index: Option<Ident>,
        value: Ident,
        iterable: Id<Expr>,
        body: Id<ast::Block>,
    ) -> Option<Stmt> {
        self.reborrow_in_place(iterable);
        let (items_type, span) = (self.body.exprs[iterable].ty, self.body.exprs.span(iterable));
        let types = &self.checker.tables.types;
        let (array, borrow) = match types[items_type] {
            Type::Reference { target, mutable } => (target, Some(mutable)),
            Type::Slice { mutable, .. } => (items_type, Some(mutable)),
            _ => (items_type, None),
        };
        // After an error, the body is still checked, with an invalid `value`.
        // A slice's length is read when the loop starts.
        let (element, length) = types[array].elements().unwrap_or_else(|| {
            if items_type != TypeId::INVALID {
                self.checker.not_supported(
                    span,
                    "`for` over values other than ranges, arrays and slices",
                );
            }
            (TypeId::INVALID, Some(0))
        });
        if borrow.is_none() && !self.checker.tables.types.is_copy(element) {
            let owner = self.checker.current_declaration();
            let array_text = self.checker.type_text(array);
            let element_text = self.checker.type_text(element);
            let diagnostic = Diagnostic::new(
                diagnostics::PARTIAL_MOVE,
                "cannot move an element out of its array",
            )
            .label(
                owner,
                span,
                format!(
                    "`for` takes each element of this `{array_text}`, and `{element_text}` moves"
                ),
            )
            .help(
                format!(
                    "loop over `&{}` for a reference to each element",
                    self.checker.module().ast.file.slice(span)
                ),
                Vec::new(),
            );
            self.checker.report(diagnostic);
        }
        // The unnamed `items`, in a block of its own that ends after the loop.
        let body_span = self.checker.module().ast.blocks.span(body);
        let whole = Span::new(span.start as usize, body_span.end as usize);
        let holder = self.body.add(
            Block {
                parent: Some(self.block),
                statements: List::EMPTY,
            },
            whole,
        );
        let outer = std::mem::replace(&mut self.block, holder);
        let items = self.add_hidden_variable(items_type, false, span);
        self.body.keep_temporaries(iterable, items);
        let let_items = self.body.add(
            Stmt::Let {
                variable: items,
                value: Some(iterable),
            },
            span,
        );
        // `for index in 0..N`, each pass first setting `value`.
        let usize = self.checker.tables.types.usize;
        let pointer_bits = self.checker.tables.types.target.pointer_bits;
        let mut constant = |number: u64| {
            let value = constant::Value::Integer(Limbs::new(pointer_bits, &[number]));
            let constant = Expr {
                ty: usize,
                kind: ExprKind::Constant(value),
            };
            self.body.add(constant, span)
        };
        let start = constant(0);
        let step = constant(1); // `usize` is its own step type
        let end = if let Some(length) = length {
            constant(length)
        } else {
            let read = self.body.add(
                Expr {
                    ty: items_type,
                    kind: ExprKind::Variable(items),
                },
                span,
            );
            let length = Expr {
                ty: usize,
                kind: ExprKind::Length(read),
            };
            self.body.add(length, span)
        };
        let range = self.body.add(
            Expr {
                ty: (self.checker.tables.types.range(usize)).expect("`usize` is an integer"),
                kind: ExprKind::Range {
                    start,
                    end,
                    step,
                    inclusive: false,
                },
            },
            span,
        );
        let enclosing = self.open_block(body);
        let start = self.body.blocks.span(self.block).start;
        let counter = match index {
            Some(index) => self.declare_block_variable(usize, index, start),
            None => self.add_hidden_variable(usize, false, span),
        };
        let (element_value, value_type) = self.array_element(items, counter, element, borrow, span);
        let variable = self.declare_block_variable(value_type, value, start);
        let let_value = self.body.add(
            Stmt::Let {
                variable,
                value: Some(element_value),
            },
            value.span,
        );
        let body = self.check_loop_body(body, enclosing, &[let_value]);
        let range = self.body.add(
            Stmt::ForRange {
                index: None,
                value: Some(counter),
                range,
                body,
            },
            whole,
        );
        self.block = outer;
        let statements: [NonZeroU32; 2] = [let_items.into(), range.into()];
        self.body.blocks[holder].statements = self.body.children.lists.add(&statements);
        Some(Stmt::Block(holder))
    }

    /// The value `check_for_array` gives `value` each pass, and its type:
    /// `items[counter]`, or `&items.*[counter]` or `&mut items.*[counter]`
    /// when `borrow` says `items` is a `&` or `&mut` reference to an array
    /// of `element` (`&items[counter]` or `&mut items[counter]` for a
    /// slice, as `s[i]` is written).
    pub(super) fn array_element(
        &mut self,
        items: Id<Variable>,
        counter: Id<Variable>,
        element: TypeId,
        borrow: Option<bool>,
        span: Span,
    ) -> (Id<Expr>, TypeId) {
        let read = Expr {
            ty: self.body.variables[items].ty,
            kind: ExprKind::Variable(items),
        };
        let mut place = self.body.add(read, span);
        if let Type::Reference { target, .. } =
            self.checker.tables.types[self.body.variables[items].ty]
        {
            let referred = Expr {
                ty: target,
                kind: ExprKind::Dereference(place),
            };
            place = self.body.add(referred, span);
        }
        let at = self.body.add(
            Expr {
                ty: self.body.variables[counter].ty,
                kind: ExprKind::Variable(counter),
            },
            span,
        );
        let read = self.body.add(
            Expr {
                ty: element,
                kind: ExprKind::Index {
                    array: place,
                    index: at,
                },
            },
            span,
        );
        let Some(mutable) = borrow else {
            return (read, element);
        };
        let ty = self.checker.reference_type(mutable, element);
        let reference = Expr {
            ty,
            kind: ExprKind::Borrow(read),
        };
        (self.body.add(reference, span), ty)
    }
}

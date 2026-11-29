//! The dispatch for what reaches into a value: `value.field`,
//! `array[index]`, `&array[start..end]` and `reference.*`. Each asks the
//! type table what the value's type has (`elements`, `has_fields`,
//! `pointee`) and hands the work to the concept that owns it (`arrays.rs`,
//! `slices.rs`, `structs.rs`), reporting a type that has none. A value whose
//! type each copy decides gives a value each copy computes
//! (`Expr::UNDECIDED`).

use arena::Id;
use diagnostics::Diagnostic;
use model::ModuleId;
use model::entries;
use model::semantic_types::Integer;
use model::semantic_types::Type;
use model::semantic_types::TypeId;
use model::thir;
use model::thir::Expr;
use model::thir::ExprKind;
use source::Span;
use tree::ast;
use tree::ast::Ident;
use tree::ast::WrittenRange;

use crate::Checker;
use crate::base::builder::ThirBuilder;
use crate::base::scope::Owner;
use crate::concepts::arrays;
use crate::concepts::slices;
use crate::concepts::structs;

impl ThirBuilder<'_, '_> {
    /// `value.field`: a field of a struct, or of the struct a reference or
    /// typed raw pointer points to; or `len`, an array's, a slice's or a
    /// `&str`'s, read without going through a reference to it.
    pub(super) fn check_field(&mut self, value: Id<ast::Expr>, field: Ident) -> Expr {
        let value = self.add_expr(value, None);
        let ty = self.body.exprs[value].ty;
        let viewed = self.checker.types[ty].pointee().unwrap_or(ty);
        let span = self.body.exprs.span(value);
        let types = &self.checker.types;
        // `&str` has a length as a slice does: an address, then a length.
        if types[viewed].elements().is_some() || types[viewed].is_slice_shaped() {
            return arrays::check_length(self, value, viewed, field);
        }
        if types[viewed].has_fields() {
            let place = self.through_pointer(value, span);
            if self.body.exprs[place].ty == TypeId::INVALID {
                return Expr::INVALID; // reported: a raw pointer it cannot go through
            }
            return structs::check_field(self, place, field);
        }
        if types[viewed].is_decided_per_copy() {
            return Expr::UNDECIDED;
        }
        if viewed == TypeId::INVALID {
            return Expr::INVALID;
        }
        // Through a raw pointer, what it reaches is checked first.
        let place = self.through_pointer(value, span);
        let ty = self.body.exprs[place].ty;
        if ty != TypeId::INVALID {
            let message = format!("`{}` has no fields", self.checker.type_text(ty));
            self.checker
                .error(diagnostics::INVALID_OPERATION, message, field.span);
        }
        Expr::INVALID
    }

    /// `array[index]`, written at `span`: an element of an array or slice
    /// in a place, or of one a reference or typed raw pointer points to. A
    /// written range slices, which only `&` does.
    pub(super) fn check_index(
        &mut self,
        array: Id<ast::Expr>,
        index: Id<ast::Expr>,
        span: Span,
    ) -> Expr {
        let tree = &self.checker.module().ast;
        if tree.written_range(index).is_some() {
            let message = format!("slicing borrows; write `&{}`", tree.file.slice(span));
            self.checker
                .error(diagnostics::INVALID_OPERATION, message, span);
            return Expr::INVALID;
        }
        let array = self.add_expr(array, None);
        let array = self.through_pointer(array, self.body.exprs.span(array));
        let ty = self.body.exprs[array].ty;
        let index = self.add_expr(index, Some(self.checker.types.usize));
        let types = &self.checker.types;
        if types[ty].elements().is_some() {
            if let Type::Range { .. } = types[self.body.exprs[index].ty] {
                let index_span = self.body.exprs.span(index);
                self.checker
                    .not_supported(index_span, "range values as indexes");
                return Expr::INVALID;
            }
            return arrays::check_element(self, array, index);
        }
        if types[ty].is_decided_per_copy() {
            return Expr::UNDECIDED;
        }
        if ty != TypeId::INVALID {
            let message = format!("`{}` cannot be indexed", self.checker.type_text(ty));
            let span = self.body.exprs.span(array);
            self.checker
                .error(diagnostics::INVALID_OPERATION, message, span);
        }
        Expr::INVALID
    }

    /// The integer type of the checked index `index`; `None` after an error,
    /// reported here for a type that is not an integer.
    pub(crate) fn integer_index(&mut self, index: Id<Expr>) -> Option<Integer> {
        let ty = self.body.exprs[index].ty;
        match self.checker.types[ty] {
            Type::Integer(integer) => Some(integer),
            Type::Invalid => None,
            _ => {
                let message = format!(
                    "an index must be an integer, found `{}`",
                    self.checker.type_text(ty)
                );
                let span = self.body.exprs.span(index);
                self.checker
                    .error(diagnostics::TYPE_MISMATCH, message, span);
                None
            }
        }
    }

    /// `&array[start..end]`, `&mut` when `mutable`, where `indexed` is
    /// `array[start..end]`, its index a written range: a slice of an array
    /// or slice in a place, or of one a reference points to
    /// (`slices::check_slice`). A step is an error.
    pub(super) fn check_slice(&mut self, mutable: bool, indexed: Id<ast::Expr>) -> Expr {
        let tree = &self.checker.module().ast;
        let ast::Expr::Index {
            value: array,
            index: range,
        } = tree.exprs[indexed]
        else {
            unreachable!("the caller found an index")
        };
        let Some(WrittenRange {
            inclusive,
            start,
            end,
            step,
        }) = tree.written_range(range)
        else {
            unreachable!("the caller found a written range")
        };
        if let Some(step) = step {
            let step_span = tree.exprs.span(step);
            self.checker.error(
                diagnostics::INVALID_OPERATION,
                "a slice has no step",
                step_span,
            );
            return Expr::INVALID;
        }
        let array = self.add_expr(array, None);
        let array_span = self.body.exprs.span(array);
        // shortcut: a slice through a raw pointer holds no loan; allow it,
        // as `&p.*` is, when a program needs it.
        if let Type::RawPointer { .. } = self.checker.types[self.body.exprs[array].ty] {
            self.checker
                .not_supported(array_span, "slices taken through raw pointers");
            return Expr::INVALID;
        }
        // Written `r[i..j]`, so a message names that, as `r[i]`.
        let array = self.through_pointer(array, tree.exprs.span(indexed));
        let ty = self.body.exprs[array].ty;
        let types = &self.checker.types;
        if types[ty].elements().is_some() {
            return slices::check_slice(self, mutable, array, ty, [start, end], inclusive, range);
        }
        if types[ty].is_decided_per_copy() {
            // The ends are checked as any slice's.
            slices::check_slice_ends(self, [start, end], inclusive, ty, None, range);
            return Expr::UNDECIDED;
        }
        if ty != TypeId::INVALID {
            let message = format!("`{}` cannot be sliced", self.checker.type_text(ty));
            self.checker
                .error(diagnostics::INVALID_OPERATION, message, array_span);
        }
        Expr::INVALID
    }

    /// `reference.*`, written at `span`: the value a reference, an interface
    /// reference or a typed raw pointer points to.
    pub(super) fn check_dereference(&mut self, reference: Id<ast::Expr>, span: Span) -> Expr {
        let reference = self.add_expr(reference, None);
        let ty = self.body.exprs[reference].ty;
        let types = &self.checker.types;
        if let Some(target) = types[ty].pointee() {
            return self.dereference(reference, target);
        }
        if types[ty].is_decided_per_copy() {
            return Expr::UNDECIDED;
        }
        if ty == TypeId::INVALID {
            return Expr::INVALID;
        }
        let help = matches!(types[ty], Type::Slice { .. }).then(|| {
            let file = &self.checker.module().ast.file;
            slices::lend_again_help(file.slice(self.body.exprs.span(reference)))
        });
        let message = format!(
            "`.*` needs a reference or a typed raw pointer, found `{}`",
            self.checker.type_text(ty)
        );
        let file = &self.checker.module().ast.file;
        let mut error =
            Diagnostic::new(diagnostics::INVALID_OPERATION, message).label(file, span, "");
        if let Some(help) = help {
            error = error.help(help, Vec::new());
        }
        self.checker.report(error);
        Expr::INVALID
    }

    /// `value`, or what it refers to when it is a reference or a typed raw
    /// pointer, added at `span`: a field or an element is reached through
    /// the pointer, and a reference lent again lends what it refers to.
    pub(crate) fn through_pointer(&mut self, value: Id<Expr>, span: Span) -> Id<Expr> {
        let Some(target) = self.checker.types[self.body.exprs[value].ty].pointee() else {
            return value;
        };
        let referred = self.dereference(value, target);
        self.body.add(referred, span)
    }

    /// What `reference`, whose type refers to `target`, refers to: a place.
    fn dereference(&mut self, reference: Id<Expr>, target: TypeId) -> Expr {
        let span = self.body.exprs.span(reference);
        // A pointer only names its target, which may hold it (`*Node` in
        // `Node`): reaching through it uses the target as a value, invalid
        // for a struct with an error, where lowering stops.
        let target = self.checker.value_type_at(target, span);
        let ty = match self.checker.types[self.body.exprs[reference].ty] {
            Type::RawPointer { .. } if target != TypeId::INVALID => {
                let held = self.checker.reached_through_pointer(target, span);
                held.unwrap_or(TypeId::INVALID)
            }
            _ => target,
        };
        // Lowering takes a place only from a variable or a temporary.
        self.make_place(reference);
        Expr {
            ty,
            kind: ExprKind::Dereference(reference),
        }
    }
}

impl<'p> Checker<'p> {
    /// The names that may follow `.` on a value of the type `ty`, of the
    /// table in use, written in `module`, with what each stands for: what
    /// `check_field` reads, `len` of an array, a slice or `&str`, which no
    /// declaration declares, a struct's fields; then what a call with a dot
    /// finds (`method`), the functions taking `self` of the type the value
    /// is or points to, another module's only when exported, and an
    /// interface's methods. None for any other type, an open one included.
    pub fn member_names(
        &mut self,
        ty: TypeId,
        module: ModuleId,
    ) -> Vec<(&'p str, Option<thir::FactKind>)> {
        let viewed = self.types[ty].pointee().unwrap_or(ty);
        if self.types[viewed].elements().is_some() || self.types[viewed].is_slice_shaped() {
            return vec![("len", None)];
        }
        let Some(owner) = self.types[viewed].definition() else {
            return Vec::new();
        };
        let modules = self.modules;
        // Its members, in order.
        let members: Vec<&'p str> = match model::program::entry(modules, owner).kind {
            entries::EntryKind::Struct { .. } => {
                model::program::field_names(modules, owner).collect()
            }
            entries::EntryKind::Interface { .. } => (model::program::method_names(modules, owner)
                .into_iter()
                .flatten())
            .collect(),
            _ => Vec::new(),
        };
        let member = |(place, name)| (name, Some(thir::FactKind::Member { owner, place }));
        let mut names: Vec<_> = (0..).zip(members).map(member).collect();
        if let Some(declared_in) = self.functions_of(viewed) {
            let elsewhere = declared_in.module != module;
            let functions = self.names_in(declared_in.module, Owner::Type(declared_in));
            names.extend(
                functions
                    .filter(|&(name, symbol)| {
                        let thir::Symbol::Function(function) = symbol else {
                            return false;
                        };
                        let takes_self = model::program::entry(modules, function)
                            .function()
                            .takes_self;
                        takes_self && (!elsewhere || model::program::is_exported(name))
                    })
                    .map(|(name, symbol)| (name, Some(thir::FactKind::Name(symbol)))),
            );
        }
        names
    }
}

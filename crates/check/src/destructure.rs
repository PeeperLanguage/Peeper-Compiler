//! Destructuring: taking a value apart into names, which cannot fail. A
//! shape, `( )`, `[ ]` or `.{ }`, names parts of the value, each read where
//! it is (`ExprKind::Part`); a name is given the part, `_` skips it, and a
//! `...` stands for the parts left out. A `let` takes a value apart this
//! way (`destructure`); a `match` takes it apart the same way and adds its
//! own tests (`pattern.rs`). Each concept answers for its own shape:
//! tuples, arrays and structs.

use std::num;

use arena::Id;
use diagnostics::Diagnostic;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::ast;

use crate::base::builder;
use crate::concepts::arrays;
use crate::concepts::structs;
use crate::concepts::tuples;

/// How the names a pattern gives are bound, as what holds the pattern says.
#[derive(Clone, Copy)]
pub(crate) struct Binds {
    /// `Some(mutable)` when each name is given a reference into the value,
    /// not the value itself, moved or copied as `let` would.
    pub(crate) lends: Option<bool>,
    /// Where the names are visible from (`thir::Variable::visible_from`): a
    /// `match` arm's block's start, or the end of a destructuring `let`.
    pub(crate) visible_from: u32,
}

/// The statements that give the names `target`, what a `let` takes the
/// value `value`, a place, apart into, as `binds` says: a name, `_`, or a
/// shape of the same, which cannot fail. `None` after an error, with each
/// name declared.
pub(crate) fn destructure(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    target: Id<ast::Pattern>,
    binds: Binds,
) -> Option<Vec<Id<thir::Stmt>>> {
    let tree = &builder.checker.module().ast;
    let span = tree.patterns.span(target);
    match tree.patterns[target] {
        ast::Pattern::Binding => Some(vec![bind(builder, value, binds, ast::Ident { span })]),
        // A field named without `as` gives its own name.
        ast::Pattern::Field {
            field,
            pattern: None,
        } => Some(vec![bind(builder, value, binds, field)]),
        ast::Pattern::Wildcard => Some(Vec::new()),
        ast::Pattern::Struct(_) | ast::Pattern::Array(_) | ast::Pattern::Tuple(_) => {
            let shape = shape_parts(builder, value, target);
            for &item in &shape.unplaced {
                declare_unknown_names(builder, item, binds.visible_from);
            }
            let mut complete = shape.complete;
            let mut bindings = Vec::new();
            // Each part is taken apart after an error, for its own errors
            // and names.
            for (part, item) in shape.placed {
                match destructure(builder, part, item, binds) {
                    Some(given) => bindings.extend(given),
                    None => complete = false,
                }
            }
            complete.then_some(bindings)
        }
        // The parser reported it: a test, or no name where one goes.
        ast::Pattern::Invalid => None,
        ast::Pattern::Value(_)
        | ast::Pattern::Path { .. }
        | ast::Pattern::None
        | ast::Pattern::Present(_)
        | ast::Pattern::Field {
            pattern: Some(_), ..
        }
        | ast::Pattern::Rest => unreachable!("a `let` takes a value apart into names and shapes"),
    }
}

/// What a shape names of a value. After an error in the shape, reported,
/// the patterns it could not place go to whoever takes the value apart,
/// who declares the names they give as it reads them.
pub(crate) struct ShapeParts {
    /// Each part the shape places, read from the value (`read_part`), with
    /// the pattern written for it.
    pub(crate) placed: Vec<(Id<thir::Expr>, Id<ast::Pattern>)>,
    pub(crate) unplaced: Vec<Id<ast::Pattern>>,
    /// Whether the shape itself has no error.
    pub(crate) complete: bool,
}

/// What `shape`, a struct, array or tuple pattern, names of `value`, a
/// place: each concept answers for its own shape.
pub(crate) fn shape_parts(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    shape: Id<ast::Pattern>,
) -> ShapeParts {
    match builder.checker.module().ast.patterns[shape] {
        ast::Pattern::Struct(_) => structs::struct_parts(builder, value, shape),
        ast::Pattern::Array(_) => arrays::array_parts(builder, value, shape),
        ast::Pattern::Tuple(_) => tuples::tuple_parts(builder, value, shape),
        _ => unreachable!("a shape is a struct, array or tuple pattern"),
    }
}

/// The part at `place`, of the type `ty`, of `value`, a place, for the
/// pattern written at `span`: read where it is, not moved out of it.
pub(crate) fn read_part(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    place: u64,
    ty: semantic_types::TypeId,
    span: Span,
) -> Id<thir::Expr> {
    let part = thir::Expr {
        ty,
        kind: thir::ExprKind::Part { value, place },
    };
    builder.body.add(part, span)
}

/// Each of `items`, the items of an array or tuple pattern written at
/// `span`, but its `...`, with the place of the part it names: the items
/// before the `...` from the first part on, the ones after it up to the
/// last. Without a `...` they name each of the `count` parts (`what`:
/// "element") of a value of the type `ty`; with one, at most as many.
/// `None` after reporting that they do not. A count each copy decides
/// (`None`) is checked in each copy; the own check, never lowered, places
/// the items after a `...` as they are written.
pub(crate) fn placed_parts(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    items: &[Id<ast::Pattern>],
    ty: semantic_types::TypeId,
    count: Option<u64>,
    what: &str,
    span: Span,
) -> Option<Vec<(u64, Id<ast::Pattern>)>> {
    let tree = &builder.checker.module().ast;
    let is_rest = |item: Id<ast::Pattern>| matches!(tree.patterns[item], ast::Pattern::Rest);
    let rest = items.iter().any(|&item| is_rest(item));
    let named = items.iter().filter(|&&item| !is_rest(item)).count() as u64;
    let left_out = match count {
        Some(count) if named > count || !rest && named < count => {
            let message = format!(
                "`{}` has {count} {what}{}, and this pattern names {named}",
                builder.checker.type_text(ty),
                if count == 1 { "" } else { "s" },
            );
            let help = if named > count {
                "name fewer"
            } else {
                "name each, or add `...` for the rest"
            };
            builder.checker.report(
                Diagnostic::new(diagnostics::TYPE_MISMATCH, message)
                    .label(builder.checker.current_declaration(), span, "")
                    .help(help, Vec::new()),
            );
            return None;
        }
        Some(count) => count - named,
        None => 0,
    };
    let mut placed = Vec::with_capacity(items.len());
    let mut place = 0;
    let mut past_rest = false;
    for &item in items {
        if !is_rest(item) {
            placed.push((place, item));
            place += 1;
        } else if !past_rest {
            past_rest = true;
            place += left_out;
        }
    }
    Some(placed)
}

/// The statement that declares `name` in the current block and sets it to
/// `value`, or to a reference into it, as `binds` says.
pub(crate) fn bind(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    binds: Binds,
    name: ast::Ident,
) -> Id<thir::Stmt> {
    let value = match binds.lends {
        None => value,
        Some(mutable) => {
            let target = builder.body.exprs[value].ty;
            let ty = (builder.checker.tables.types)
                .intern(semantic_types::Type::Reference { mutable, target });
            let borrow = thir::Expr {
                ty,
                kind: thir::ExprKind::Borrow(value),
            };
            builder.body.add(borrow, name.span)
        }
    };
    let ty = builder.body.exprs[value].ty;
    let variable = builder.declare_block_variable(ty, name, binds.visible_from);
    builder.body.add(
        thir::Stmt::Let {
            variable,
            value: Some(value),
        },
        name.span,
    )
}

/// Declares, in the current block, each name `target`, what a `let` takes
/// a value apart into, gives, of no known type, visible from
/// `visible_from`, so their uses report nothing more after an error.
fn declare_unknown_names(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    target: Id<ast::Pattern>,
    visible_from: u32,
) {
    let tree = &builder.checker.module().ast;
    let unknown = semantic_types::TypeId::INVALID;
    let span = tree.patterns.span(target);
    match tree.patterns[target] {
        ast::Pattern::Binding => {
            builder.declare_block_variable(unknown, ast::Ident { span }, visible_from);
        }
        // Without a pattern, the field's own name is given.
        ast::Pattern::Field {
            field,
            pattern: None,
        } => {
            builder.declare_block_variable(unknown, field, visible_from);
        }
        ast::Pattern::Field {
            pattern: Some(pattern),
            ..
        } => declare_unknown_names(builder, pattern, visible_from),
        ast::Pattern::Array(parts) | ast::Pattern::Tuple(parts) | ast::Pattern::Struct(parts) => {
            for part in tree.children.lists.items(parts) {
                declare_unknown_names(builder, part, visible_from);
            }
        }
        ast::Pattern::Wildcard | ast::Pattern::Rest | ast::Pattern::Invalid => {}
        ast::Pattern::Value(_)
        | ast::Pattern::Path { .. }
        | ast::Pattern::None
        | ast::Pattern::Present(_) => {
            unreachable!("a `let` takes a value apart into names and shapes")
        }
    }
}

/// `bindings`, the statements that set the names a pattern of `subject`
/// gives, then, when one of them takes a value that moves, a statement that
/// moves the whole value: a pattern reads its parts without moving them
/// (`ExprKind::Part`), and no value is left with a part moved. Moving it
/// out of what a reference points to is reported where it is lowered.
pub(crate) fn with_whole_moved(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    subject: Subject,
    mut bindings: Vec<Id<thir::Stmt>>,
) -> Vec<Id<thir::Stmt>> {
    if subject.lends.is_some() {
        return bindings; // each name is a reference
    }
    let types = &builder.checker.tables.types;
    let moving = bindings.iter().find(|&&binding| {
        let thir::Stmt::Let { variable, .. } = builder.body.stmts[binding] else {
            unreachable!("a pattern's name is set by a `let`")
        };
        !types.is_copy(builder.body.variables[variable].ty)
    });
    if let Some(&moving) = moving {
        let span = builder.body.stmts.span(moving);
        let whole = subject.place(builder, span);
        bindings.push(builder.body.add(thir::Stmt::Expression(whole), span));
    }
    bindings
}

/// The value a pattern takes apart, as `match` and a destructuring `let`
/// read it: held by a variable, a field of one, or a reference in an
/// unnamed variable, from which a place of the value is made again for each
/// use.
#[derive(Clone, Copy)]
pub(crate) struct Subject {
    /// A read of the variable, or of fields of the variable, that holds it.
    held: Id<thir::Expr>,
    /// `Some(mutable)` when `held` is a reference to the value.
    through: Option<bool>,
    /// `Some(mutable)` when names are given references into the value: one
    /// written `&value` or `&mut value`, or held by a reference.
    pub(crate) lends: Option<bool>,
    /// The type of the value: the reference's target when held by one.
    pub(crate) value_type: semantic_types::TypeId,
}

impl Subject {
    /// The value, a place, for the code at `span`.
    pub(crate) fn place(
        self,
        builder: &mut builder::ThirBuilder<'_, '_, '_>,
        span: Span,
    ) -> Id<thir::Expr> {
        // `held` read again, from its variable out through its fields.
        let mut fields = Vec::new();
        let mut held = self.held;
        while let thir::ExprKind::Field { value, index } = builder.body.exprs[held].kind {
            fields.push((builder.body.exprs[held].ty, index));
            held = value;
        }
        let mut read = builder.body.add(builder.body.exprs[held].clone(), span);
        for (ty, index) in fields.into_iter().rev() {
            let field = thir::Expr {
                ty,
                kind: thir::ExprKind::Field { value: read, index },
            };
            read = builder.body.add(field, span);
        }
        if self.through.is_none() {
            return read;
        }
        let value = thir::Expr {
            ty: self.value_type,
            kind: thir::ExprKind::Dereference(read),
        };
        builder.body.add(value, span)
    }
}

/// The value a value of the type `ty` gives to take apart, and
/// `Some(mutable)` when it is reached through a reference, which then lends
/// its parts instead of giving them.
pub(crate) fn reached(
    types: &semantic_types::Types,
    ty: semantic_types::TypeId,
) -> (semantic_types::TypeId, Option<bool>) {
    match types[ty] {
        semantic_types::Type::Reference { target, mutable } => (target, Some(mutable)),
        _ => (ty, None),
    }
}

/// The value `checked` as a pattern reads it, with the statement that sets
/// its unnamed variable added to `statements` when it needs one: a variable
/// and fields of one are read where they are, a reference's target through
/// it; another part of a place (an element, what a reference points to) is
/// lent, not moved out of the place, so its place is found once.
pub(crate) fn subject(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    checked: Id<thir::Expr>,
    statements: &mut Vec<num::NonZeroU32>,
) -> Subject {
    let span = builder.body.exprs.span(checked);
    let ty = builder.body.exprs[checked].ty;
    let (value_type, written_through) = reached(&builder.checker.tables.types, ty);
    let mut root = checked;
    while let thir::ExprKind::Field { value, .. } = builder.body.exprs[root].kind {
        root = value;
    }
    if written_through.is_none()
        && matches!(builder.body.exprs[root].kind, thir::ExprKind::Variable(_))
    {
        return Subject {
            held: checked,
            through: None,
            lends: None,
            value_type,
        };
    }
    let lent = written_through.is_none()
        && matches!(
            builder.body.exprs[checked].kind,
            thir::ExprKind::Field { .. }
                | thir::ExprKind::Index { .. }
                | thir::ExprKind::Dereference(_)
        );
    let (value, through) = if lent {
        let reference = builder
            .checker
            .tables
            .types
            .intern(semantic_types::Type::Reference {
                mutable: false,
                target: value_type,
            });
        let borrow = thir::Expr {
            ty: reference,
            kind: thir::ExprKind::Borrow(checked),
        };
        (builder.body.add(borrow, span), Some(false))
    } else {
        builder.reborrow_in_place(checked);
        (checked, written_through)
    };
    let held_type = builder.body.exprs[value].ty;
    let variable = builder.add_hidden_variable(held_type, false, span);
    builder.body.keep_temporaries(value, variable);
    let set = builder.body.add(
        thir::Stmt::Let {
            variable,
            value: Some(value),
        },
        span,
    );
    statements.push(set.into());
    let held = thir::Expr {
        ty: held_type,
        kind: thir::ExprKind::Variable(variable),
    };
    Subject {
        held: builder.body.add(held, span),
        through,
        lends: written_through,
        value_type,
    }
}

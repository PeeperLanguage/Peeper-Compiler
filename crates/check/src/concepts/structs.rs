//! Structs: checking `struct { name: Type, ... }` declarations,
//! `Type::{ name = value, ... }` literals, `.{ name, ... }` patterns, and
//! reading a field, as in `point.x`. The checker gives a `Type::Struct`, an
//! `ExprKind::RecordLiteral`, an `ExprKind::Field` and, for a pattern, an
//! `ExprKind::Part` for each field, so the phases after it know nothing of
//! this file. Which values have fields, the dispatch decides
//! (`expression/places.rs`).

use crate::base::builder;
use arena::Id;
use arena::List;
use diagnostics::Diagnostic;
use diagnostics::suggest::nearest_name;
use ids::DefId;
use model::editor_facts;

use model::layout;
use model::semantic_types;
use model::thir;
use source::Span;
use std::num;
use tree::ast;
use tree::ast::Ident;

use crate::Checker;
use crate::pattern;

/// The type a struct type written at `span` names: none yet, as only a
/// declared struct is checked.
pub(crate) fn resolve_struct_type(
    checker: &mut Checker<'_, '_>,
    span: Span,
) -> semantic_types::TypeId {
    checker.not_supported(span, "struct types")
}

/// The type the struct declaration `definition`, written `written` with
/// `fields`, declares, its fields laid out for the target. Given an open
/// type, as in its own check, it stays a name: each copy is laid out.
pub(crate) fn declare_struct_type(
    checker: &mut Checker<'_, '_>,
    fields: List<ast::Field>,
    definition: DefId,
    written: ast::TypeDecl,
) -> semantic_types::TypeId {
    // A table kept from an earlier compile holds it defined (`undefine`).
    let named = checker.declared_name(definition);
    checker.tables.types.undefine(named);
    let tree = &checker.module().ast;
    let mut field_types = Vec::with_capacity(fields.len());
    let name_of = |field: Id<ast::Field>| tree.children.fields[field].name;
    for (index, field) in tree.children.lists.items(fields).enumerate() {
        let ast::Field { name, ty } = tree.children.fields[field];
        let member = editor_facts::FactKind::Member {
            owner: definition,
            place: index as u32,
        };
        checker.record(name.span, member);
        let text = name.text(&tree.file);
        // A struct has few fields, so the ones before are searched.
        let mut before = tree.children.lists.items(fields).take(index).map(name_of);
        if let Some(first) = before.find(|first| first.text(&tree.file) == text) {
            let diagnostic = Diagnostic::redeclared(
                checker.current_declaration(),
                text,
                "struct",
                name.span,
                first.span,
            );
            checker.report(diagnostic);
        }
        // A struct held by value is checked here: one that holds
        // itself, however deep, is a cycle, as is one a reference
        // field reaches: a reference's target is a complete type.
        // A raw pointer's need not be (`resolve_type`).
        field_types.push(checker.resolve_value_type(ty));
    }
    // Invalid when a field is, as an array is when its element
    // is, so no later phase lays out a field it cannot.
    if field_types.contains(&semantic_types::TypeId::INVALID) {
        return semantic_types::TypeId::INVALID;
    }
    if checker.tables.types.is_open(named) {
        return named;
    }
    let record = layout::record(&checker.tables.types, field_types.into());
    let layout::Representation::Record { size, holders, .. } = record else {
        unreachable!("`record` makes a record")
    };
    let mut ty = checker.fits_target(named, size, written.name.span);
    if checker.reports_too_many_holders(named, holders, written.name.span) {
        ty = semantic_types::TypeId::INVALID;
    }
    if ty != semantic_types::TypeId::INVALID {
        checker.tables.types.define_struct(named, record);
    }
    ty
}

/// `.{ name = value, ... }`, written at `span`, of the struct type
/// `expected`: a struct value with each field set once. A field that is
/// unknown, set twice or missing is reported.
pub(crate) fn check_struct_literal(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    fields: List<ast::FieldValue>,
    span: Span,
    expected: Option<semantic_types::TypeId>,
) -> thir::Expr {
    let tree = &builder.checker.module().ast;
    let ty = expected.unwrap_or_else(|| {
        let message = "this struct literal needs its type: write `Type::{` in place of `.{`";
        builder
            .checker
            .error(diagnostics::MISSING_TYPE, message, span)
    });
    let Some(definition) = struct_definition(builder, ty, span) else {
        let open = builder.checker.tables.types[ty].is_decided_per_copy();
        // For their own errors; what each field's type is, is not known.
        for field in tree.children.lists.items(fields) {
            let value = tree.children.field_values[field].value;
            builder.add_expr(value, Some(semantic_types::TypeId::INVALID));
        }
        if open {
            return thir::Expr::UNDECIDED;
        }
        return thir::Expr::INVALID;
    };
    // Where each field is set, by its index.
    let count = model::program::field_names(builder.checker.modules, definition).count();
    let mut set: Vec<Option<Span>> = vec![None; count];
    let mut checked: Vec<num::NonZeroU32> = Vec::with_capacity(fields.len());
    for field in tree.children.lists.items(fields) {
        let ast::FieldValue { name, value } = tree.children.field_values[field];
        let Some((index, field_type)) = field_index(builder, ty, name) else {
            builder.add_expr(value, Some(semantic_types::TypeId::INVALID)); // for its own errors
            continue;
        };
        if let Some(first) = set[index] {
            report_named_twice(builder, name, first, "set");
            builder.add_expr(value, None);
            continue;
        }
        set[index] = Some(name.span);
        let value = builder.add_required(value, field_type);
        let index = index as u32;
        checked.push(
            builder
                .body
                .add(thir::FieldValue { index, value }, name.span)
                .into(),
        );
    }
    if let Some(message) = missing_fields(builder, definition, ty, &set) {
        builder
            .checker
            .error(diagnostics::MISSING_FIELD, message, span);
    }

    thir::Expr {
        ty,
        kind: thir::ExprKind::RecordLiteral(builder.body.children.lists.add(&checked)),
    }
}

/// `.{ name, name as pattern, .. }`, the struct pattern `pattern`, written
/// at `span`, taking apart `value`, a place of a struct: each field it
/// names, read as a part of `value`, is bound by its own name, as `binds`
/// says, or matched by the pattern after `as` (`pattern::check_part`). A
/// field that is unknown or named twice is reported, and so are the fields
/// left out without a last `..`. `None` after an error, with each name
/// declared.
pub(crate) fn check_struct_pattern(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    value: Id<thir::Expr>,
    pattern: Id<ast::Pattern>,
    binds: pattern::Binds,
    span: Span,
) -> Option<pattern::CheckedPattern> {
    let tree = &builder.checker.module().ast;
    let ast::Pattern::Struct(items) = tree.patterns[pattern] else {
        unreachable!("only a struct pattern is checked here")
    };
    let ty = builder.body.exprs[value].ty;
    let Some(definition) = struct_definition(builder, ty, span) else {
        pattern::declare_unknown_names(builder, pattern, binds.visible_from);
        return None;
    };
    // Where each field is named, by its index.
    let count = model::program::field_names(builder.checker.modules, definition).count();
    let mut named: Vec<Option<Span>> = vec![None; count];
    let mut rest = false;
    let mut failed = false;
    let mut checked = pattern::CheckedPattern {
        test: None,
        bindings: Vec::new(),
        matches: pattern::Matches::Every,
    };
    for item in tree.children.lists.items(items) {
        let (field, inner) = match tree.patterns[item] {
            ast::Pattern::Field { field, pattern } => (field, pattern),
            ast::Pattern::Rest => {
                rest = true;
                continue;
            }
            // The parser reported it.
            _ => {
                failed = true;
                continue;
            }
        };
        let Some((index, field_type)) = field_index(builder, ty, field) else {
            pattern::declare_unknown_names(builder, item, binds.visible_from);
            failed = true;
            continue;
        };
        if let Some(first) = named[index] {
            report_named_twice(builder, field, first, "named");
            pattern::declare_unknown_names(builder, item, binds.visible_from);
            failed = true;
            continue;
        }
        named[index] = Some(field.span);
        if let Some(inner) = inner {
            let part = (index as u32, field_type);
            failed |= !pattern::check_part(builder, value, part, inner, binds, &mut checked);
            continue;
        }
        let part = thir::Expr {
            ty: field_type,
            kind: thir::ExprKind::Part {
                value,
                place: index as u32,
            },
        };
        let part = builder.body.add(part, field.span);
        (checked.bindings).push(pattern::bind(builder, part, binds, field));
    }
    if !rest && let Some(message) = missing_fields(builder, definition, ty, &named) {
        builder.checker.report(
            Diagnostic::new(diagnostics::MISSING_FIELD, message)
                .label(builder.checker.current_declaration(), span, "")
                .help("name each, or end the pattern with `..`", Vec::new()),
        );
        failed = true;
    }
    (!failed).then_some(checked)
}

/// The declaration of `ty`, the struct type a literal or a pattern written
/// at `span` lists the fields of. `None` for a type with no fields:
/// reported, unless it was reported where it was written, or each copy
/// decides it, as `T` in a generic function, whose own check reads no
/// fields.
fn struct_definition(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    ty: semantic_types::TypeId,
    span: Span,
) -> Option<DefId> {
    let types = &builder.checker.tables.types;
    if has_fields(builder.checker, ty) {
        return types[ty].definition();
    }
    if ty != semantic_types::TypeId::INVALID && !types[ty].is_decided_per_copy() {
        let message = format!("`{}` is not a struct", builder.checker.type_text(ty));
        builder
            .checker
            .error(diagnostics::TYPE_MISMATCH, message, span);
    }
    None
}

/// Reports `field`, already `done` at `first` in the same literal or
/// pattern: "set" or "named".
fn report_named_twice(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    field: Ident,
    first: Span,
    done: &str,
) {
    let text = field.text(&builder.checker.module().ast.file);
    let owner = builder.checker.current_declaration();
    builder.checker.report(
        Diagnostic::new(
            diagnostics::DUPLICATE_FIELD,
            format!("field `{text}` is {done} twice"),
        )
        .label(owner, field.span, "")
        .label(owner, first, format!("first {done} here")),
    );
}

/// The error for the fields of `definition`, the struct type `ty`, that
/// `given`, by field index, leaves out; `None` when it leaves out none.
fn missing_fields(
    builder: &builder::ThirBuilder<'_, '_, '_>,
    definition: DefId,
    ty: semantic_types::TypeId,
    given: &[Option<Span>],
) -> Option<String> {
    let missing: Vec<String> = model::program::field_names(builder.checker.modules, definition)
        .zip(given)
        .filter(|(_, given)| given.is_none())
        .map(|(name, _)| format!("`{name}`"))
        .collect();
    if missing.is_empty() {
        return None;
    }
    let fields = if missing.len() == 1 {
        "field"
    } else {
        "fields"
    };
    Some(format!(
        "missing {fields} {} in `{}`",
        missing.join(", "),
        builder.checker.type_text(ty)
    ))
}

/// Whether a value of `ty` has fields: a struct, a copy or one given an
/// open type, whose fields are read with what it is given.
pub(crate) fn has_fields(checker: &Checker<'_, '_>, ty: semantic_types::TypeId) -> bool {
    match checker.tables.types[ty] {
        semantic_types::Type::Struct { .. } => true,
        semantic_types::Type::Named { definition, .. } => matches!(
            model::program::entry(checker.modules, definition).kind,
            model::entries::EntryKind::Struct { .. }
        ),
        _ => false,
    }
}

/// `place.name`: the field `name` of `place`, a checked struct in a place.
pub(crate) fn check_field(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    place: Id<thir::Expr>,
    name: Ident,
) -> thir::Expr {
    let ty = builder.body.exprs[place].ty;
    let Some((index, field_type)) = field_index(builder, ty, name) else {
        return thir::Expr::INVALID;
    };
    thir::Expr {
        ty: field_type,
        kind: thir::ExprKind::Field {
            value: place,
            index: index as u32,
        },
    }
}

/// The index of the field `name` of the struct type `ty`, in declaration
/// order, and its type; `None` after reporting that the type has no such
/// field, with its nearest field name. A struct given an open type has no
/// copy holding its fields' types: they are read with what it is given
/// (`part_types_given`).
fn field_index(
    builder: &mut builder::ThirBuilder<'_, '_, '_>,
    ty: semantic_types::TypeId,
    name: Ident,
) -> Option<(usize, semantic_types::TypeId)> {
    let (semantic_types::Type::Struct { definition, .. }
    | semantic_types::Type::Named { definition, .. }) = builder.checker.tables.types[ty]
    else {
        unreachable!("only a struct has fields")
    };
    let file = &builder.checker.module().ast.file;
    let text = name.text(file);
    let modules = builder.checker.modules;
    let Some(index) =
        model::program::field_names(modules, definition).position(|field| field == text)
    else {
        let message = format!("`{}` has no field `{text}`", builder.checker.type_text(ty));
        let fields = model::program::field_names(modules, definition).map(|field| (field, 0));
        let meant = nearest_name(text, fields).map(str::to_string);
        builder
            .checker
            .report_unknown(diagnostics::UNKNOWN_FIELD, name.span, message, meant);
        return None;
    };
    let member = editor_facts::FactKind::Member {
        owner: definition,
        place: index as u32,
    };
    builder.checker.record(name.span, member);
    let field_type =
        if let semantic_types::Type::Named { arguments, .. } = builder.checker.tables.types[ty] {
            let parts = (builder.checker).part_types_given(definition, arguments, name.span);
            parts[index].expect("a field has a type")
        } else {
            let members = builder.checker.tables.types.members(ty);
            members.expect("a struct has members").fields[index]
        };
    Some((index, field_type))
}

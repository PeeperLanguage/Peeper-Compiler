//! Checking a function body into THIR: its statements, and the names its
//! blocks declare.

mod assignments;
mod loops;

use std::num::NonZeroU32;

use arena::Id;
use arena::List;
use diagnostics::Diagnostic;
use ids::ConstArguments;
use ids::DeclarationCopy;
use mir::constant;
use model::editor_facts::FactKind;
use model::semantic_types::CheckedConstant;
use model::semantic_types::ConstArgument;
use model::semantic_types::Type;
use model::semantic_types::TypeId;
use model::thir;
use model::thir::Block;
use model::thir::Body;
use model::thir::ExprKind;
use model::thir::Local;
use model::thir::Stmt;
use model::thir::Symbol;
use model::thir::Variable;
use source::Span;
use tree::ast;
use tree::ast::Ident;

use crate::Checker;
use crate::Checking;
use crate::Frame;
use crate::base::builder;

impl Checker<'_, '_> {
    /// Puts in `body` the THIR of the function `copy`, given its checked
    /// `signature` and use at `used_at`. Records its facts, as the body's
    /// one check, when the compile keeps them (`Checker::record`), and sets
    /// `has_errors` when the body has an error (`Body`);
    /// what `body` held is dropped, its memory kept. False, with `body`
    /// untouched, for a function without a body or whose signature had
    /// an error. A function a copy is made for, given nothing, is checked
    /// as its signature is, each type parameter standing for itself and no
    /// value for a `const` one (`own_arguments`): what its body names is
    /// found, and it reports what is wrong whatever those are.
    pub fn check_body(
        &mut self,
        copy: DeclarationCopy,
        signature: TypeId,
        used_at: Span,
        body: &mut Body,
    ) -> bool {
        let DeclarationCopy {
            definition,
            arguments,
        } = copy;
        let module = definition.module.index();
        let reported = self.tables.module_checks[module].findings.len();
        let Type::Function {
            parameters, result, ..
        } = &self.tables.types[signature]
        else {
            return false; // the signature's error was reported
        };
        let (parameters, result) = (parameters.clone(), *result);
        let arguments = match arguments {
            ConstArguments::NONE => self.own_arguments(definition),
            copy => copy,
        };
        self.tables.begin_result(Checking::Body(copy));
        // The body works with its signature's types, what they hold too.
        self.tables.read_copy(copy);
        self.read_types(Some(signature));
        let frame = Frame {
            definition,
            arguments,
            used_at,
            records_facts: true,
        };
        let has_body = self.in_frame(frame, |checker| {
            let function = checker.function_declaration(definition);
            let Some(block) = function.body else {
                return false;
            };
            let tree = &checker.module().ast;
            body.clear();
            let mut builder = builder::ThirBuilder::new(checker, body, result);
            let outermost = builder.body.add(
                Block {
                    parent: None,
                    statements: List::EMPTY,
                },
                tree.blocks.span(block),
            );
            builder.declare_parameters(function.signature, arguments, &parameters, outermost);
            if copy.arguments == ConstArguments::NONE {
                builder.record_body_parameters(definition);
            }
            // The `where` check has separate locals. Names after `in` in
            // the body's facts must refer to the body's bindings.
            for origin in tree.children.lists.items(function.signature.origins) {
                let span = tree.children.names.span(origin);
                if let Some(&position) = builder.innermost.get(tree.file.slice(span)) {
                    let local = builder.names[position].local;
                    builder
                        .checker
                        .record(span, FactKind::Name(Symbol::Local(local)));
                }
            }
            // The body's names are a scope inside the parameters' own, so a
            // `let` there may hide a parameter, as an inner block's may hide
            // an outer name.
            builder.block_start = builder.names.len();
            let statements = builder.check_statements(&[], tree.blocks[block].statements);
            builder.body.blocks[outermost].statements = statements;
            true
        });
        self.tables.end_result();
        if !has_body {
            return false;
        }
        // A part of the signature that failed was reported with the signature,
        // and so was what a call of another function with such a signature
        // leaves here: an invalid expression, with nothing reported again.
        body.has_errors = parameters.contains(&TypeId::INVALID)
            || result == TypeId::INVALID
            || self.tables.module_checks[module].findings[reported..]
                .iter()
                .any(|finding| finding.diagnostic.is_error())
            || (body.exprs.ids()).any(|id| matches!(body.exprs[id].kind, ExprKind::Invalid));
        true
    }
}

impl<'a, 'p> builder::ThirBuilder<'a, '_, 'p> {
    /// Links signature facts to the parameters that actually bound in the
    /// body, in source order, and records accepted `const` value parameters
    /// that had no signature fact. Rejected parameters remain signature facts.
    fn record_body_parameters(&mut self, definition: ids::DefId) {
        let Some(by_result) = &mut self.checker.tables.facts else {
            return;
        };
        // The signature's facts, which its own result found.
        let signature = Checking::Declaration(ids::DeclarationCopy {
            definition,
            arguments: ConstArguments::NONE,
        });
        if let Some(facts) = by_result.get_mut(&signature) {
            let variables = self
                .names
                .iter()
                .filter_map(|declared| match declared.local {
                    local @ Local::Variable(_) => Some((self.body.declared_at(local), local)),
                    Local::Constant(_) => None,
                });
            let mut variables = variables.peekable();
            for fact in facts.iter_mut() {
                if matches!(fact.kind, FactKind::Parameter { .. })
                    && let Some(&(span, local)) = variables.peek()
                    && fact.span == span
                {
                    fact.kind = FactKind::Name(Symbol::Local(local));
                    variables.next();
                }
            }
        }
        for declared in &self.names {
            if let local @ Local::Constant(_) = declared.local {
                let span = self.body.declared_at(local);
                self.checker
                    .record(span, FactKind::Name(Symbol::Local(local)));
            }
        }
    }

    /// Declares the parameters of `signature`, of the function being
    /// checked, in `scope`: each one that is not `const` as a variable of
    /// its type in `types`, and each `const` value as a constant, the value
    /// `arguments` give it or, in the function's own body or signature
    /// (`own_arguments`), one known by its type only, each copy giving the
    /// value (`CheckedConstant::PerCopy`). A type parameter, `<T>` or
    /// `const T: type`, is a type (`resolve_global`). Nothing is recorded
    /// (`check_body`).
    pub(crate) fn declare_parameters(
        &mut self,
        signature: ast::Signature,
        arguments: ConstArguments,
        types: &[TypeId],
        scope: Id<Block>,
    ) {
        let tree = &self.checker.module().ast;
        // Empty, so nothing is allocated, for a function without `const` parameters.
        let given = self.checker.tables.types.arguments(arguments).to_vec();
        // The type parameters come first (`copy_parameters`).
        let mut given = given.into_iter().skip(signature.type_parameter_count());
        let mut types = types.iter();
        let visible_from = Some(self.body.blocks.span(scope).start);
        for (place, parameter) in tree.children.lists.items(signature.parameters).enumerate() {
            let parameter = tree.children.params[parameter];
            let name = parameter.name.unwrap_or_default();
            if !parameter.constant {
                let ty = *types
                    .next()
                    .expect("the signature has each parameter that is not `const`");
                let variable = self.body.add(
                    Variable {
                        ty,
                        mutable: parameter.mutable,
                        initialized: true,
                        scope,
                        visible_from: None,
                        name: Some(name.text(&tree.file).into()),
                    },
                    name.span,
                );
                let local = Local::Variable(variable);
                self.bind(name, local, "parameter list", visible_from);
                continue;
            }
            let given = given.next();
            if !matches!(tree.types[parameter.ty], ast::Type::Type) {
                // A copy is given the value; the own check knows only its
                // type, which the signature already read, with its facts.
                let constant = if let Some(ConstArgument::Value(constant)) = given {
                    constant
                } else {
                    let frame =
                        (self.checker.tables.stack.last()).expect("a declaration is being checked");
                    let (definition, used_at) = (frame.definition, frame.used_at);
                    let ty = self.checker.const_value_type(definition, place, used_at);
                    CheckedConstant::PerCopy(ty)
                };
                let constant = thir::LocalConstant {
                    value: Some(constant),
                    scope,
                    visible_from: None,
                };
                let constant = self.body.constants.push(constant, name.span);
                let local = Local::Constant(constant);
                self.bind(name, local, "parameter list", visible_from);
            }
        }
    }

    /// The THIR of `statements`, in the current block, after `first`, a
    /// statement the checker made for the block. In a copy, the statements
    /// after an `if` its constants decided that always leaves the block are
    /// not checked: they may be wrong for those constants, as `n - 1` past
    /// `if n == 0 { return 0; }` for an unsigned `n` of 0.
    fn check_statements(&mut self, first: &[Id<Stmt>], statements: List<ast::Stmt>) -> List<Stmt> {
        let mut checked: Vec<NonZeroU32> = Vec::with_capacity(first.len() + statements.len());
        checked.extend(first.iter().map(|&statement| NonZeroU32::from(statement)));
        // A copy's constants may rule out code.
        let in_copy = self.checker.in_copy();
        for written in self.checker.module().ast.children.lists.items(statements) {
            if let Some(statement) = self.check_statement(written, &mut checked) {
                checked.push(statement.into());
                // A decided `if` is checked as the one way it takes; code
                // after a written `return` is checked, as in any function.
                let decided = matches!(
                    self.checker.module().ast.stmts[written],
                    ast::Stmt::If { .. }
                ) && !matches!(self.body.stmts[statement], Stmt::If { .. });
                if in_copy && decided && self.leaves(statement) {
                    break;
                }
            }
        }
        self.body.children.lists.add(&checked)
    }

    /// Whether the checked `statement` always leaves its block: by
    /// `return`, `panic`, `break` or `continue`, or by a block or `if`
    /// whose every way through does.
    fn leaves(&self, statement: Id<Stmt>) -> bool {
        match self.body.stmts[statement] {
            Stmt::Return(_) | Stmt::Panic(_) | Stmt::Break | Stmt::Continue => true,
            Stmt::Block(block) => self.block_leaves(block),
            Stmt::If {
                then,
                otherwise: Some(otherwise),
                ..
            } => self.block_leaves(then) && self.leaves(otherwise),
            _ => false,
        }
    }

    /// Whether the checked `block`'s last statement always leaves it
    /// (`leaves`).
    pub(crate) fn block_leaves(&self, block: Id<Block>) -> bool {
        let statements = self.body.blocks[block].statements;
        let last = self.body.children.lists.items(statements).last();
        last.is_some_and(|last| self.leaves(last))
    }

    /// The THIR of `block`; the names it declares end with it. It is added
    /// before the blocks inside it.
    pub(crate) fn check_block(&mut self, block: Id<ast::Block>) -> Id<Block> {
        let enclosing = self.open_block(block);
        self.close_block(block, enclosing, &[])
    }

    /// A block inside the current one, made for the code at `span`, of the
    /// statements `build` gives, which declare no name; the hidden
    /// variables `build` makes end with it. It is added before the blocks
    /// `build` adds.
    pub(crate) fn add_block(
        &mut self,
        span: Span,
        build: impl FnOnce(&mut Self) -> Vec<Id<Stmt>>,
    ) -> Id<Block> {
        let block = Block {
            parent: Some(self.block),
            statements: List::EMPTY,
        };
        let block = self.body.add(block, span);
        let enclosing = std::mem::replace(&mut self.block, block);
        let statements: Vec<NonZeroU32> = build(self).into_iter().map(Id::into).collect();
        self.block = enclosing;
        self.body.blocks[block].statements = self.body.children.lists.add(&statements);
        block
    }

    /// Makes `block` the current block, for names declared before its
    /// statements; gives the enclosing block and where its names start, for
    /// `close_block`.
    pub(crate) fn open_block(&mut self, block: Id<ast::Block>) -> (Id<Block>, usize) {
        let opened = Block {
            parent: Some(self.block),
            statements: List::EMPTY,
        };
        let opened = self
            .body
            .add(opened, self.checker.module().ast.blocks.span(block));
        let start = std::mem::replace(&mut self.block_start, self.names.len());
        (std::mem::replace(&mut self.block, opened), start)
    }

    /// Checks the statements of `block`, opened by `open_block`, after
    /// `first` (`check_statements`), and makes `enclosing` the current block
    /// again.
    pub(crate) fn close_block(
        &mut self,
        block: Id<ast::Block>,
        enclosing: (Id<Block>, usize),
        first: &[Id<Stmt>],
    ) -> Id<Block> {
        let statements =
            self.check_statements(first, self.checker.module().ast.blocks[block].statements);
        let closed = self.block;
        for declared in self.names.drain(self.block_start..).rev() {
            match declared.hides {
                Some(outer) => self.innermost.insert(declared.name, outer),
                None => self.innermost.remove(declared.name),
            };
        }
        (self.block, self.block_start) = enclosing;
        self.body.blocks[closed].statements = statements;
        closed
    }

    /// A variable of the current block with no name, made for the code at
    /// `span`.
    pub(crate) fn add_hidden_variable(
        &mut self,
        ty: TypeId,
        mutable: bool,
        span: Span,
    ) -> Id<Variable> {
        let variable = Variable {
            ty,
            mutable,
            initialized: true,
            scope: self.block,
            visible_from: None,
            name: None,
        };
        self.body.add(variable, span)
    }

    /// Declares `name` in the current block as `local`, visible from
    /// `visible_from` (`bind`), recorded as what it is where it is declared.
    pub(crate) fn declare(&mut self, name: Ident, local: Local, visible_from: Option<u32>) {
        if self.bind(name, local, "block", visible_from) {
            self.checker
                .record(name.span, FactKind::Name(Symbol::Local(local)));
        }
    }

    /// Brings `name` into the current scope as `local`, the `place` messages
    /// name: a block, or the parameter list, a scope of its own around the
    /// body's (`check_body`); whether it did. Then `local` is visible from
    /// `visible_from` (`Variable::visible_from`). It may shadow a name of an
    /// outer scope until the scope ends. A name the scope already declares is
    /// reported and keeps its first meaning. A type's name, built-in or
    /// declared, is reported and stays the type's: a value never hides a
    /// type.
    fn bind(&mut self, name: Ident, local: Local, place: &str, visible_from: Option<u32>) -> bool {
        let text = name.text(&self.checker.module().ast.file);
        if text.is_empty() {
            return false; // missing after a syntax error
        }
        if let Some(&position) = self.innermost.get(text)
            && position >= self.block_start
        {
            let first = self.body.declared_at(self.names[position].local);
            let diagnostic = Diagnostic::redeclared(
                self.checker.current_declaration(),
                text,
                place,
                name.span,
                first,
            );
            self.checker.report(diagnostic);
            return false;
        }
        // No local holds a type's name, so only top-level names can clash.
        let symbol = self.checker.resolve_global(text);
        if self
            .checker
            .report_type_name_taken(name.span, symbol, "a value")
        {
            return false;
        }
        let hides = self.innermost.insert(text, self.names.len());
        self.names.push(builder::Declared {
            name: text,
            local,
            hides,
        });
        match local {
            Local::Variable(variable) => {
                self.body.variables[variable].visible_from = visible_from;
            }
            Local::Constant(constant) => {
                self.body.constants[constant].visible_from = visible_from;
            }
        }
        true
    }

    /// What the name written at `span` stands for: a name of the current
    /// block or an outer one, else a top-level name (`Checker::resolve_global`),
    /// recorded (`Checker::record`). `None` after reporting that nothing
    /// declares it.
    pub(crate) fn resolve(&mut self, span: Span) -> Option<Symbol> {
        let name = self.checker.module().ast.file.slice(span);
        let symbol = if let Some(&position) = self.innermost.get(name) {
            Symbol::Local(self.names[position].local)
        } else {
            let Some(symbol) = self.checker.resolve_global(name) else {
                let locals = self.names.iter().map(|declared| declared.name);
                self.checker.report_unknown_name(name, span, locals);
                return None;
            };
            symbol
        };
        self.checker.record(span, FactKind::Name(symbol));
        Some(symbol)
    }

    /// The THIR of `statement`; `None` for a `const`, which only declares a
    /// name, and for a statement with an error. A destructuring `let` is a
    /// `let` for each name it gives: those before the last are added to
    /// `checked`, the current block's statements.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    fn check_statement(
        &mut self,
        statement: Id<ast::Stmt>,
        checked: &mut Vec<NonZeroU32>,
    ) -> Option<Id<Stmt>> {
        // Blocks in blocks and long `else if` chains are a deep recursion.
        source::grow_stack(|| {
            let tree = &self.checker.module().ast;
            let span = tree.stmts.span(statement);
            // A statement cut short makes no name visible.
            let visible_after = |value: Option<Id<ast::Expr>>| {
                let cut_short = value.is_some_and(|value| tree.ends_in_hole(value));
                (!cut_short).then_some(span.end)
            };
            let checked_statement = match tree.stmts[statement] {
                ast::Stmt::Block(block) => Stmt::Block(self.check_block(block)),
                // The statement itself, so a name it declares stays visible.
                ast::Stmt::Unsafe(inner) => {
                    let enclosing = std::mem::replace(&mut self.in_unsafe, true);
                    let last = self.check_statement(inner, checked);
                    self.in_unsafe = enclosing;
                    return last;
                }
                ast::Stmt::Let {
                    mutable,
                    name,
                    ty,
                    value,
                } => self.check_let_statement(mutable, name, ty, value, visible_after(value)),
                ast::Stmt::Const(declaration) => {
                    let value = self.check_const_statement(declaration);
                    let ast::Decl::Const {
                        name,
                        value: written,
                        ..
                    } = tree.decls[declaration]
                    else {
                        unreachable!("a const statement holds a const declaration")
                    };
                    let constant = thir::LocalConstant {
                        value,
                        scope: self.block,
                        visible_from: None,
                    };
                    let constant = self.body.constants.push(constant, name.span);
                    self.declare(name, Local::Constant(constant), visible_after(written));
                    return None;
                }
                ast::Stmt::Return(value) => Stmt::Return(self.check_return_value(span, value)),
                ast::Stmt::Panic(message) => self.check_panic(message)?,
                ast::Stmt::Match { subject, arms } => {
                    crate::concepts::matching::check_match(self, subject, arms, span)
                }
                ast::Stmt::Expression(value) => Stmt::Expression(self.add_expr(value, None)),
                ast::Stmt::Assign { target, op, value } => self.assign(target, op, value, span)?,
                ast::Stmt::If {
                    condition,
                    then,
                    otherwise,
                } => {
                    let condition = self.add_required(condition, TypeId::BOOL);
                    // A copy holds only the branch its constants choose.
                    let chosen = if let ExprKind::Constant(constant::Value::Bool(taken)) =
                        self.body.exprs[condition].kind
                        && self.checker.in_copy()
                    {
                        Some(taken)
                    } else {
                        None
                    };
                    match chosen {
                        Some(true) => Stmt::Block(self.check_block(then?)),
                        Some(false) => {
                            return otherwise
                                .and_then(|otherwise| self.check_statement(otherwise, checked));
                        }
                        None => {
                            let then = self.check_block(then?); // missing after a syntax error
                            // A block or an `if`, which adds nothing before it.
                            let otherwise = otherwise.and_then(|otherwise| {
                                self.check_statement(otherwise, &mut Vec::new())
                            });
                            Stmt::If {
                                condition,
                                then,
                                otherwise,
                            }
                        }
                    }
                }
                // `let .{ a, b } = value;`: a `let` for each name, in this
                // block, so the names stay visible after it.
                ast::Stmt::Destructure { pattern, value } => {
                    let value = self.add_expr(value, None);
                    let subject = crate::pattern::subject(self, value, checked);
                    let place = subject.place(self, span);
                    let binds = crate::pattern::Binds {
                        lends: subject.lends,
                        visible_from: span.end,
                    };
                    let pattern_span = self.checker.module().ast.patterns.span(pattern);
                    let pattern = crate::pattern::check_pattern(self, place, pattern, binds)?;
                    if !matches!(pattern.matches, crate::pattern::Matches::Every) {
                        let message = "`let` takes apart every value, and this pattern \
                                       does not match every one";
                        self.checker.report(
                            Diagnostic::new(diagnostics::MISSING_CASE, message)
                                .label(self.checker.current_declaration(), pattern_span, "")
                                .help("use `match`, with an arm for the others", Vec::new()),
                        );
                    }
                    let bindings =
                        crate::pattern::with_whole_moved(self, subject, pattern.bindings);
                    let (&last, before) = bindings.split_last()?;
                    checked.extend(before.iter().map(|&binding| NonZeroU32::from(binding)));
                    return Some(last);
                }
                ast::Stmt::Loop { control, body } => 'checked: {
                    let mut condition = None;
                    if let Some(control) = control {
                        let checked = self.check_expr(control, None);
                        let control_span = tree.exprs.span(control);
                        if let Type::Range { .. } = self.checker.tables.types[checked.ty] {
                            let range = self.body.add(checked, control_span);
                            break 'checked self.check_for_range(None, None, range, body?);
                        }
                        let checked = self.require(checked, control, TypeId::BOOL);
                        condition = Some(self.body.add(checked, control_span));
                    }
                    let body = body.map(|body| {
                        let enclosing = self.open_block(body);
                        self.check_loop_body(body, enclosing, &[])
                    });
                    Stmt::Loop {
                        condition,
                        body: body?, // missing after a syntax error
                    }
                }
                ast::Stmt::ForIn {
                    index,
                    value,
                    iterable,
                    body,
                } => {
                    let iterable = self.add_expr(iterable, None);
                    let types = &self.checker.tables.types;
                    let ty = self.body.exprs[iterable].ty;
                    let walked = if let Type::Reference { target, .. } = types[ty] {
                        target
                    } else {
                        ty
                    };
                    // What walking a type each copy decides means, each copy
                    // decides; the own check, never lowered, checks the body
                    // as a range's.
                    if matches!(types[ty], Type::Range { .. })
                        || types[walked].is_decided_per_copy()
                    {
                        self.check_for_range(index, Some(value), iterable, body?)
                    } else {
                        self.check_for_array(index, value, iterable, body?)?
                    }
                }
                ast::Stmt::Break | ast::Stmt::Continue if self.loops == 0 => {
                    let jump = if let ast::Stmt::Break = tree.stmts[statement] {
                        "break"
                    } else {
                        "continue"
                    };
                    let message = format!("`{jump}` outside a loop");
                    self.checker
                        .error(diagnostics::INVALID_STATEMENT, message, span);
                    return None;
                }
                ast::Stmt::Break => Stmt::Break,
                ast::Stmt::Continue => Stmt::Continue,
            };
            Some(self.body.add(checked_statement, span))
        })
    }

    /// `panic message;`: the message is a plain string literal.
    fn check_panic(&mut self, message: Id<ast::Expr>) -> Option<Stmt> {
        let tree = &self.checker.module().ast;
        let message = tree.unparenthesized(message);
        let span = tree.exprs.span(message);
        // shortcut: a plain string literal only, as there are no run-time
        // strings; take a string value once there are.
        if !matches!(
            tree.exprs[message],
            ast::Expr::String(ast::StringKind::Plain)
        ) {
            let checked = self.add_expr(message, None);
            if self.body.exprs[checked].ty != TypeId::INVALID {
                let what = "`panic` messages other than string literals";
                self.checker.not_supported(span, what);
            }
            return None;
        }
        let message = self.string_literal(span, TypeId::STR);
        Some(Stmt::Panic(self.body.add(message, span)))
    }
}

#[cfg(test)]
mod tests;

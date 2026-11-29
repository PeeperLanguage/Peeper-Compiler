//! What an editor asks of a program, answered the same way for the language
//! server and for the web page: what hover shows at a place, where the name
//! there is declared, and which names may be written there. Each answer
//! checks the declaration at the place, recording what each of its names
//! stands for, and reads that check; what
//! else it needs, such as another module's constant, the checker works out
//! when asked. Each driver gives the programs that hold the file asked about
//! and turns the answer into its own format.

mod completion;
mod markdown;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::Arc;

use check::Checker;
use model::ConstArguments;
use model::DeclarationCopy;
use model::DefId;
use model::ModuleId;
use model::machine::Machine;
use model::program::Module;
use model::program::Program;
use model::semantic_types;
use model::thir;
use source::SourceFile;
use source::Span;
use tree::ast;

/// What hover shows at the 1-based `line` and UTF-16 `column` of `file`, in
/// Markdown, from a check of the declaration there in each of `programs`
/// that holds the file, in that order, for `target`: what the keyword,
/// operator or literal there is, else what the name there stands for
/// (`name_at`).
pub fn hover(
    programs: &[&Program],
    file: &Path,
    line: usize,
    column: usize,
    target: &'static Machine,
) -> Option<String> {
    let mut checks: Vec<Found> = checks_at(programs, file, line, column, target).collect();
    // A keyword, an operator or a literal is a token, not a name: asked
    // first, so `/` in `a/2` is not read as the end of `a`.
    if let Some(hover) = checks.first()?.token_doc() {
        return Some(hover);
    }
    let (found, fact) = name_at(&mut checks)?;
    if let thir::FactKind::Name(thir::Symbol::Builtin(_)) = fact.kind {
        let written = found.module().ast.file.slice(fact.span);
        let doc = semantic_types::builtin::builtin_doc(written, target.pointer_bits)?;
        return Some(markdown::doc_hover(written, &doc));
    }
    found.declaration_of(fact).map(|(_, _, hover)| hover)
}

/// The file and span where the name at the 1-based `line` and UTF-16
/// `column` of `file` is declared, from a check of the declaration there in
/// each of `programs` that holds the file (`name_at`), for `target`. A
/// built-in name is declared nowhere.
pub fn definition<'p>(
    programs: &[&'p Program],
    file: &Path,
    line: usize,
    column: usize,
    target: &'static Machine,
) -> Option<(&'p Arc<SourceFile>, Span)> {
    let mut checks: Vec<Found> = checks_at(programs, file, line, column, target).collect();
    let (found, fact) = name_at(&mut checks)?;
    if let thir::FactKind::Name(thir::Symbol::Builtin(_)) = fact.kind {
        return None;
    }
    found
        .declaration_of(fact)
        .map(|(file, declared, _)| (file, declared))
}

/// The names that may be written at the 1-based `line` and UTF-16 `column`
/// of `file` (`Found::completion`), from a check of the declaration there in
/// the first of `programs` that holds the file, for `target`.
pub fn completion<'p>(
    programs: &[&'p Program],
    file: &Path,
    line: usize,
    column: usize,
    target: &'static Machine,
) -> Option<Vec<&'p str>> {
    checks_at(programs, file, line, column, target)
        .next()?
        .completion()
}

/// What the check of the declaration at a place in one program found.
struct Found<'p> {
    modules: &'p [Module],
    module: ModuleId,
    offset: u32,                // the place, in the module's text
    declaration: Option<DefId>, // the one holding the place, checked
    checker: Checker<'p>,
    body: thir::Body, // the checked function's; empty for another declaration
    facts: Vec<thir::Fact>,
}

/// The check of the declaration at the 1-based `line` and UTF-16 `column`
/// of `file` in each of `programs` that holds it, in that order, each made
/// when asked for.
fn checks_at<'a, 'p>(
    programs: &'a [&'p Program],
    file: &'a Path,
    line: usize,
    column: usize,
    target: &'static Machine,
) -> impl Iterator<Item = Found<'p>> + 'a {
    programs.iter().filter_map(move |program| {
        let modules = program.modules.as_slice();
        let index = (modules.iter()).position(|module| Path::new(&module.ast.file.path) == file)?;
        let module = ModuleId::from_index(index);
        let file = &modules[index].ast.file;
        let offset = file.utf16_offset(line, column) as u32;
        Some(Found::check(program, module, offset, target))
    })
}

/// The name at the place each of `checks` was made for, and what it stands
/// for: a name its check recorded, a local's use giving the local where it
/// is declared; else the name of one of the module's declarations. A name
/// holds the bytes of its span, and else one ending at the place is taken,
/// as a cursor right after a word is on it; each rule is tried in every
/// check before the next.
fn name_at<'f, 'p>(checks: &'f mut [Found<'p>]) -> Option<(&'f mut Found<'p>, thir::Fact)> {
    let holds: [fn(Span, u32) -> bool; 2] = [
        |span, offset| span.start <= offset && offset < span.end,
        |span, offset| span.end == offset,
    ];
    let (index, fact) = holds.into_iter().find_map(|holds| {
        (checks.iter().enumerate()).find_map(|(index, found)| {
            let fact = found.name_holding(|span| holds(span, found.offset))?;
            Some((index, fact))
        })
    })?;
    Some((&mut checks[index], fact))
}

impl<'p> Found<'p> {
    /// Checks the declaration of `module` that holds `offset`, or a place
    /// right after it, with a fresh checker that records what each name
    /// stands for. Between declarations only an import's alias has a
    /// meaning. A program that cannot be checked (`Program::checkable`)
    /// gives none.
    fn check(
        program: &'p Program,
        module: ModuleId,
        offset: u32,
        target: &'static Machine,
    ) -> Found<'p> {
        let modules = program.modules.as_slice();
        let tree = &modules[module.index()].ast;
        let mut checker = Checker::new(modules, target, true);
        checker.use_table(module);
        if program.checkable {
            checker.declare_types(module);
        }
        let mut body = thir::Body::default();
        let declared = tree.declarations().enumerate().find(|&(_, declaration)| {
            let span = tree.decls.span(declaration);
            span.start <= offset && offset <= span.end
        });
        let declaration = declared.map(|(index, _)| DefId {
            module,
            index: index as u32,
        });
        let facts = match declared.zip(declaration) {
            _ if !program.checkable => Vec::new(),
            Some(((_, declaration), definition)) => {
                let name = tree.decls[declaration].name().span;
                match tree.decls[declaration] {
                    ast::Decl::Function(_) => {
                        let function = DeclarationCopy {
                            definition,
                            arguments: ConstArguments::NONE,
                        };
                        checker.function_type(definition, name);
                        // Without a checked body, no local its names stand
                        // for is declared (`other_facts`).
                        if checker.check_body(function, name, &mut body, true) {
                            checker.function_facts(function)
                        } else {
                            checker.other_facts(module)
                        }
                    }
                    ast::Decl::Const { .. } => {
                        checker.constant(definition, name);
                        checker.other_facts(module)
                    }
                    ast::Decl::Type(_) | ast::Decl::Alias(_) => {
                        checker.declared_type(definition, name);
                        checker.other_facts(module)
                    }
                }
            }
            None => checker.other_facts(module),
        };
        Found {
            modules,
            module,
            offset,
            declaration,
            checker,
            body,
            facts,
        }
    }

    fn module(&self) -> &'p Module {
        &self.modules[self.module.index()]
    }

    /// The text of `ty`, a type of the module's table; `None` for one the
    /// check did not find, as after an error.
    fn known_type(&self, ty: semantic_types::TypeId) -> Option<String> {
        (ty != semantic_types::TypeId::INVALID)
            .then(|| model::program::type_text(self.modules, &self.checker.types, ty))
    }

    /// The first name whose span `holds`, with what it stands for, a local's
    /// use giving the local where it is declared; else the name of one of
    /// the module's declarations.
    fn name_holding(&self, holds: impl Fn(Span) -> bool) -> Option<thir::Fact> {
        let mut names = (self.facts.iter())
            .filter(|fact| !matches!(fact.kind, thir::FactKind::Literal(_)) && holds(fact.span));
        if let Some(name) = names.next() {
            let span = match name.kind {
                thir::FactKind::Name(thir::Symbol::Local(local)) => self.body.declared_at(local),
                _ => name.span,
            };
            return Some(thir::Fact {
                span,
                kind: name.kind,
            });
        }
        let tree = &self.module().ast;
        let mut declarations = tree.declarations().enumerate();
        let (index, declaration) =
            declarations.find(|&(_, declaration)| holds(tree.decls[declaration].name().span))?;
        let definition = DefId {
            module: self.module,
            index: index as u32,
        };
        let symbol = match tree.decls[declaration] {
            ast::Decl::Function(_) => thir::Symbol::Function(definition),
            ast::Decl::Const { .. } => thir::Symbol::Constant(definition),
            ast::Decl::Type(_) | ast::Decl::Alias(_) => thir::Symbol::Type(definition),
        };
        Some(thir::Fact {
            span: tree.decls[declaration].name().span,
            kind: thir::FactKind::Name(symbol),
        })
    }

    /// What hover shows for the keyword, operator or literal at the place,
    /// if one is there: its text, or a literal's type, as a Peeper block,
    /// then what it is.
    fn token_doc(&self) -> Option<String> {
        let tree = &self.module().ast;
        let offset = self.offset;
        // Only the lexer tells a keyword from the same word in a comment or
        // a string.
        let (tokens, _) = lexer::scan(&tree.file);
        let mut tokens = tokens.iter();
        let token = tokens.find(|token| token.span.start <= offset && offset < token.span.end)?;
        // Which operator a token is (`-` subtracts or negates) the tree
        // tells: a binary one sits between its operands, a unary one starts
        // its expression. It wins over the token's own doc, which is for its
        // other uses (`&` is a bit-and or a reference).
        let (start, end) = (token.span.start, token.span.end);
        let operator = |expression| match tree.exprs[expression] {
            ast::Expr::Binary { op, left, right }
                if tree.exprs.span(left).end <= start && end <= tree.exprs.span(right).start =>
            {
                Some((op.symbol(), op.doc()))
            }
            ast::Expr::Unary { op, .. } if tree.exprs.span(expression).start == start => {
                Some((op.symbol(), op.doc()))
            }
            _ => None,
        };
        let mut operators = tree.exprs.ids().filter_map(operator);
        if let Some((shown, doc)) = operators.find(|&(symbol, _)| symbol == token.kind.text()) {
            return Some(markdown::doc_hover(shown, doc));
        }
        let doc = token.kind.doc()?;
        // A literal shows the type its check gave it; `self`, which is a
        // variable, its binding.
        let fact = self.facts.iter().find(|fact| fact.span == token.span);
        let text = token.kind.text();
        let shown = match fact.map(|fact| fact.kind) {
            Some(thir::FactKind::Literal(ty)) => {
                model::program::type_text(self.modules, &self.checker.types, ty)
            }
            Some(thir::FactKind::Name(thir::Symbol::Local(thir::Local::Variable(variable)))) => {
                let variable = self.body.variables[variable];
                binding(
                    variable.mutable,
                    text,
                    self.known_type(variable.ty).as_deref(),
                )
            }
            Some(thir::FactKind::Parameter { ty, mutable }) => {
                binding(mutable, text, self.known_type(ty).as_deref())
            }
            _ => text.to_string(),
        };
        Some(markdown::doc_hover(&shown, doc))
    }

    /// The file and span where the name `fact` stands for is declared, and
    /// what hover shows for it. A built-in name has no declaration.
    fn declaration_of(&mut self, fact: thir::Fact) -> Option<(&'p Arc<SourceFile>, Span, String)> {
        let thir::Fact { span, kind } = fact;
        let modules = self.modules;
        let module = self.module();
        let local = |hover: String| Some((&module.ast.file, span, hover));
        match kind {
            thir::FactKind::Name(thir::Symbol::Local(thir::Local::Variable(variable))) => {
                let variable = self.body.variables[variable];
                let ty = self.known_type(variable.ty);
                local(self.variable_hover(variable.mutable, span, ty.as_deref()))
            }
            thir::FactKind::Parameter { ty, mutable } => {
                let ty = self.known_type(ty);
                local(self.variable_hover(mutable, span, ty.as_deref()))
            }
            thir::FactKind::Name(thir::Symbol::Local(thir::Local::Constant(constant))) => {
                let text = match &self.body.constants[constant] {
                    Some(semantic_types::CheckedConstant::Known(constant)) => Some(
                        markdown::ConstantText::new(modules, constant, &self.checker.types),
                    ),
                    // Each copy gives the value.
                    Some(semantic_types::CheckedConstant::PerCopy(_)) | None => None,
                };
                let tree = &module.ast;
                let mut declarations = tree.decls.ids();
                let declaration =
                    declarations.find(|&declaration| tree.decls[declaration].name().span == span);
                let hover = if let Some(declaration) = declaration {
                    markdown::declaration_hover(
                        tree,
                        declaration,
                        &module.path,
                        text.as_ref(),
                        None,
                        false,
                    )
                } else {
                    // A `const` parameter, as written: only a copy knows its value.
                    let params = &tree.children.params;
                    let parameter = (params.ids()).find(|&parameter| {
                        params[parameter].name.is_some_and(|name| name.span == span)
                    })?;
                    let written = tree.file.slice(params.span(parameter));
                    markdown::hover_text(&tree.file, &module.path, span, written, None, None)
                };
                local(hover)
            }
            thir::FactKind::Member { owner, place } => {
                let declared_in = &modules[owner.module.index()];
                let tree = &declared_in.ast;
                let path = &declared_in.path;
                let &ast::Decl::Type(written) = &tree.decls[tree.declaration(owner.index)] else {
                    unreachable!("a member's owner is a type declaration")
                };
                let (declared, hover) = match tree.types[written.ty] {
                    ast::Type::Struct { fields } => {
                        let field = (tree.children.lists.items(fields)).nth(place as usize)?;
                        let declared = tree.children.fields[field].name.span;
                        let shown = tree.file.slice(tree.children.fields.span(field));
                        let hover =
                            markdown::hover_text(&tree.file, path, declared, shown, None, None);
                        (declared, hover)
                    }
                    ast::Type::Interface { methods } => {
                        let method = (tree.children.lists.items(methods)).nth(place as usize)?;
                        let elsewhere = declared_in.path != module.path;
                        let hover =
                            markdown::declaration_hover(tree, method, path, None, None, elsewhere);
                        (tree.decls[method].name().span, hover)
                    }
                    _ => unreachable!("only a struct or an interface has members"),
                };
                Some((&tree.file, declared, hover))
            }
            thir::FactKind::Name(
                thir::Symbol::Function(definition)
                | thir::Symbol::Constant(definition)
                | thir::Symbol::Type(definition),
            ) => self.declared_hover(definition, None),
            thir::FactKind::Copy { function, ty } => {
                let copy = markdown::copy_signature(modules, function, ty, &self.checker.types);
                self.declared_hover(function.definition, Some(&copy))
            }
            thir::FactKind::Name(thir::Symbol::TypeArgument { declared, .. }) => {
                // Only a copy knows its type.
                let file = &module.ast.file;
                let binding = binding(false, file.slice(declared), Some("type"));
                let hover =
                    markdown::hover_text(file, &module.path, declared, &binding, None, None);
                Some((file, declared, hover))
            }
            thir::FactKind::Name(thir::Symbol::Module(imported)) => {
                let imported = &modules[imported.index()];
                // In a string: a highlighter would read `06_x` as a number.
                let hover = format!("```peeper\nimport \"{}\"\n```\n", imported.path);
                Some((&imported.ast.file, Span::at(0), hover))
            }
            thir::FactKind::Name(thir::Symbol::Builtin(_)) => {
                unreachable!("`hover` and `definition` answer a built-in name")
            }
            thir::FactKind::Literal(_) => unreachable!("`name_at` gives no literal"),
        }
    }

    /// What hover shows for a variable or parameter declared at `declared`
    /// in the module: its binding.
    fn variable_hover(&self, mutable: bool, declared: Span, ty: Option<&str>) -> String {
        let module = self.module();
        let file = &module.ast.file;
        let binding = binding(mutable, file.slice(declared), ty);
        markdown::hover_text(file, &module.path, declared, &binding, None, None)
    }

    /// Where `definition` is declared, and what hover shows for it: a
    /// module constant with its checked value, a function under `copy`, the
    /// signature of the copy a call made of it.
    fn declared_hover(
        &mut self,
        definition: DefId,
        copy: Option<&str>,
    ) -> Option<(&'p Arc<SourceFile>, Span, String)> {
        let modules = self.modules;
        let declared_in = &modules[definition.module.index()];
        let tree = &declared_in.ast;
        let declaration = tree.declaration(definition.index);
        let declared = tree.decls[declaration].name().span;
        let constant = match tree.decls[declaration] {
            ast::Decl::Const { .. } => self.checker.constant(definition, declared),
            _ => None,
        };
        let constant = (constant.as_ref())
            .map(|constant| markdown::ConstantText::new(modules, constant, &self.checker.types));
        let elsewhere = declared_in.path != self.module().path;
        let hover = markdown::declaration_hover(
            tree,
            declaration,
            &declared_in.path,
            constant.as_ref(),
            copy,
            elsewhere,
        );
        Some((&tree.file, declared, hover))
    }
}

/// A variable as hover shows it: `name: ty`, or `mut name: ty`; its name
/// alone when its type is not known.
fn binding(mutable: bool, name: &str, ty: Option<&str>) -> String {
    let mut binding = String::new();
    if mutable {
        binding.push_str("mut ");
    }
    binding.push_str(name);
    if let Some(ty) = ty {
        binding.push_str(": ");
        binding.push_str(ty);
    }
    binding
}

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

use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use arena::Id;
use check::Checker;
use check::Tables;
use compile::session::Session;
use ids::ConstArguments;
use ids::DeclarationCopy;
use ids::DefId;
use ids::ModuleId;
use machine::Machine;
use model::editor_facts;
use model::entries::EntryKind;
use model::program::ImportId;
use model::program::Module;
use model::program::Program;
use model::semantic_types;
use model::thir;
use source::SourceFile;
use source::Span;
use token::TokenKind;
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
    let (index, fact) = name_at(&checks)?;
    let found = &mut checks[index];
    if let editor_facts::FactKind::Name(thir::Symbol::Builtin(_)) = fact.kind {
        let written = found.module().ast.file.slice(fact.span);
        let doc = semantic_types::builtin::builtin_doc(written, target.pointer_bits)?;
        return Some(markdown::doc_hover(written, &doc));
    }
    found.name_hover(fact)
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
    let checks: Vec<Found> = checks_at(programs, file, line, column, target).collect();
    let (index, fact) = name_at(&checks)?;
    checks[index].definition_of(fact)
}

/// What a name stands for, as references count its uses: a declaration, a
/// member of a struct or interface, or a local of one function, whose
/// signature's facts and body's facts name the same locals.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Named {
    Declaration(DefId),
    Member { owner: DefId, place: u32 },
    Local { function: DefId, local: thir::Local },
}

/// What the fact `fact`, found by `by`, names, if a name.
fn named(by: check::Checking, fact: &editor_facts::Fact) -> Option<Named> {
    match fact.kind {
        editor_facts::FactKind::Name(
            thir::Symbol::Function(definition)
            | thir::Symbol::Type(definition)
            | thir::Symbol::Constant(definition),
        ) => Some(Named::Declaration(definition)),
        editor_facts::FactKind::Copy { function, .. } => {
            Some(Named::Declaration(function.definition))
        }
        editor_facts::FactKind::Member { owner, place } => Some(Named::Member { owner, place }),
        editor_facts::FactKind::Name(thir::Symbol::Local(local)) => Some(Named::Local {
            function: by.definition(),
            local,
        }),
        _ => None,
    }
}

/// Every place the name at the 1-based `line` and UTF-16 `column` of `file`
/// is written, its declaration included, in `program` as `results`, a
/// reusable compile of it, found it: the facts they kept that name the
/// same declaration, member or local. Ordered by file and place; none when
/// no name is there, or a built-in one.
pub fn references<'p>(
    program: &'p Program,
    results: &compile::Results,
    file: &Path,
    line: usize,
    column: usize,
) -> Vec<(&'p Arc<SourceFile>, Span)> {
    let target = named_at(program, results, file, line, column);
    target.map_or_else(Vec::new, |target| places_of(program, results, target))
}

/// The places `references` gives, to be written as `new_name`, or why the
/// rename is refused: `new_name` is not a name; it is written as a name
/// already where the rename reaches (the function of a local, else the
/// declaration's module and each function that uses it), so it could
/// stand for something else; it changes whether a declaration another
/// module uses is exported; or a place is in a module of a package other
/// than `package`, the project's, as a bundled library's are, which the
/// editor does not change. A lone file is in no package, and is the
/// project's.
pub fn rename<'p>(
    program: &'p Program,
    results: &compile::Results,
    package: &str,
    (file, line, column): (&Path, usize, usize),
    new_name: &str,
) -> Result<Vec<(&'p Arc<SourceFile>, Span)>, String> {
    let written = Arc::new(SourceFile::new("", new_name));
    let (tokens, errors) = lexer::scan(&written);
    let one_name = (tokens.iter())
        .filter(|token| token.kind != TokenKind::Eof)
        .count()
        == 1
        && tokens[0].kind == TokenKind::Ident
        && tokens[0].span.end as usize == new_name.len()
        && errors.is_empty();
    if !one_name {
        return Err(format!("`{new_name}` is not a name"));
    }
    let Some(target) = named_at(program, results, file, line, column) else {
        return Err("no name here to rename".to_string());
    };
    let places = places_of(program, results, target);
    // A file in no package, a lone file's, is the project's own.
    let in_other_package = |file: &SourceFile| {
        let module = program.module_of(Path::new(&file.path));
        let path = module.map(|module| module.path.as_str());
        path.and_then(|path| path.split_once(':'))
            .is_some_and(|(of, _)| of != package)
    };
    if let Some((outside, span)) = places.iter().find(|(file, _)| in_other_package(file)) {
        return Err(format!(
            "`{}` is written in `{}`, outside this project",
            outside.slice(*span),
            outside.path
        ));
    }
    let modules = program.modules.as_slice();
    let text_of = |module: ModuleId, span: Span| modules[module.index()].ast.file.slice(span);
    // The functions the rename reaches, and the names written in them.
    let reached: Vec<DefId> = match target {
        Named::Local { function, .. } => vec![function],
        Named::Declaration(_) | Named::Member { .. } => {
            let uses = (results.facts()).filter(|&(by, fact)| named(by, fact) == Some(target));
            let mut users: Vec<DefId> = uses.map(|(by, _)| by.definition()).collect();
            users.sort_by_key(|definition| (definition.module.index(), definition.index));
            users.dedup();
            users
        }
    };
    let written_there = (results.facts())
        .filter(|&(by, fact)| reached.contains(&by.definition()) && named(by, fact).is_some())
        .any(|(by, fact)| text_of(by.definition().module, fact.span) == new_name);
    // A member's names, a type's function's too, are its type's members.
    let member_of = match target {
        Named::Member { owner, .. } => Some(owner),
        Named::Declaration(definition) => {
            let declared = &modules[definition.module.index()];
            let owner = match &model::program::entry(modules, definition).kind {
                EntryKind::Function(function) => function.owner,
                _ => None,
            };
            let owner = owner.map(|owner| owner.text(&declared.ast.file));
            let index = owner.and_then(|owner| declared.names.declarations.get(owner));
            index.map(|&index| DefId {
                module: definition.module,
                index,
            })
        }
        Named::Local { .. } => None,
    };
    let declared_there = match (member_of, target) {
        (Some(owner), _) => {
            let mut fields = model::program::field_names(modules, owner);
            let methods = modules[owner.module.index()]
                .names
                .functions
                .get(&owner.index);
            fields.any(|field| field == new_name)
                || methods.is_some_and(|methods| methods.contains_key(new_name))
        }
        (None, Named::Declaration(definition)) => {
            let names = &modules[definition.module.index()].names;
            names.declarations.contains_key(new_name)
        }
        (None, Named::Member { .. } | Named::Local { .. }) => false,
    };
    if written_there || declared_there {
        return Err(format!(
            "`{new_name}` is a name already where this one is written"
        ));
    }
    if let Named::Declaration(definition) = target {
        let old = modules[definition.module.index()]
            .declarations
            .entry(definition.index);
        let old = text_of(definition.module, old.name.span);
        let elsewhere = places
            .iter()
            .any(|(file, _)| file.path != modules[definition.module.index()].ast.file.path);
        if model::program::is_exported(old) != model::program::is_exported(new_name) && elsewhere {
            return Err(format!(
                "another module uses `{old}`, and `{new_name}` would change whether it is exported"
            ));
        }
    }
    Ok(places)
}

/// What a name stands for, as an editor colors it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameClass {
    Module,
    /// A built-in type or a type alias.
    Type,
    Struct,
    Interface,
    Enum,
    TypeParameter,
    Function,
    /// A type's function, or an interface's method.
    Method,
    Field,
    EnumCase,
    Parameter,
    Variable,
    /// A `const`, at module scope or in a body.
    Constant,
}

/// Each name written in `file`, with what it stands for, from the facts
/// `results`, a reusable compile of `program`, kept: ordered by place, none
/// overlapping another. A word the lexer reads as a keyword or a built-in
/// name, such as `self`, is the grammar's to color, and has none. Empty
/// when no module of `program` is `file`.
pub fn name_classes(
    program: &Program,
    results: &compile::Results,
    file: &Path,
) -> Vec<(Span, NameClass)> {
    let modules = program.modules.as_slice();
    let holds_file = |id: &&ModuleId| Path::new(&modules[id.index()].ast.file.path) == file;
    let Some(&module) = program.order.iter().find(holds_file) else {
        return Vec::new();
    };
    let facts: Vec<(check::Checking, &editor_facts::Fact)> = (results.facts())
        .filter(|&(by, _)| by.definition().module == module)
        .collect();
    // A function's parameters are the locals its signature's facts name.
    let parameters: Vec<(DefId, thir::Local)> = (facts.iter())
        .filter_map(|&(by, fact)| match (by, fact.kind) {
            (
                check::Checking::Declaration(_),
                editor_facts::FactKind::Name(thir::Symbol::Local(local)),
            ) => Some((by.definition(), local)),
            _ => None,
        })
        .collect();
    let declared_class = |definition: DefId| match &model::program::entry(modules, definition).kind
    {
        EntryKind::Function(function) if function.owner.is_some() => NameClass::Method,
        EntryKind::Function(_) => NameClass::Function,
        EntryKind::Constant => NameClass::Constant,
        EntryKind::Struct { .. } => NameClass::Struct,
        EntryKind::Interface { .. } => NameClass::Interface,
        EntryKind::Enum { .. } => NameClass::Enum,
        EntryKind::Alias => NameClass::Type,
    };
    let written = &modules[module.index()].ast.file;
    let is_word = |span: Span| {
        let text = written.slice(span);
        (token::KEYWORDS.iter().chain(token::NAMES)).any(|word| word.text() == text)
    };
    let used = (facts.iter()).filter_map(|&(by, fact)| {
        if is_word(fact.span) {
            return None;
        }
        let class = match fact.kind {
            editor_facts::FactKind::Name(thir::Symbol::Module(_)) => NameClass::Module,
            editor_facts::FactKind::Name(thir::Symbol::Case { .. }) => {
                unreachable!("a case's fact is a member (`FactKind::named`)")
            }
            editor_facts::FactKind::Name(
                thir::Symbol::Function(definition)
                | thir::Symbol::Constant(definition)
                | thir::Symbol::Type(definition),
            ) => declared_class(definition),
            editor_facts::FactKind::Copy { function, .. } => declared_class(function.definition),
            editor_facts::FactKind::Name(thir::Symbol::Builtin(_)) => NameClass::Type,
            editor_facts::FactKind::Name(thir::Symbol::TypeArgument { .. }) => {
                NameClass::TypeParameter
            }
            editor_facts::FactKind::Name(thir::Symbol::Local(thir::Local::Constant(_))) => {
                NameClass::Constant
            }
            editor_facts::FactKind::Name(thir::Symbol::Local(local)) => {
                if parameters.contains(&(by.definition(), local)) {
                    NameClass::Parameter
                } else {
                    NameClass::Variable
                }
            }
            editor_facts::FactKind::Member { owner, .. } => {
                match model::program::entry(modules, owner).kind {
                    EntryKind::Interface { .. } => NameClass::Method,
                    EntryKind::Enum { .. } => NameClass::EnumCase,
                    _ => NameClass::Field,
                }
            }
            editor_facts::FactKind::Parameter { .. } => NameClass::Parameter,
            editor_facts::FactKind::Literal(_)
            | editor_facts::FactKind::PathType(_)
            | editor_facts::FactKind::Part(_) => {
                return None;
            }
        };
        Some((fact.span, class))
    });
    // A declaration's own name is not a fact: its check names what it declares.
    let declared = (modules[module.index()].declarations.in_order()).map(|(index, entry)| {
        let class = declared_class(DefId { module, index });
        (entry.name.span, class)
    });
    let mut classes: Vec<(Span, NameClass)> = used.chain(declared).collect();
    classes.sort_by_key(|&(span, _)| (span.start, span.end));
    let mut end = 0;
    classes.retain(|&(span, _)| {
        let apart = span.start >= end;
        end = end.max(span.end);
        apart
    });
    classes
}

/// What the name at the 1-based `line` and UTF-16 `column` of `file` stands
/// for, from the facts `results` kept, else the declaration whose name is
/// there; `None` for no name, or a built-in one.
fn named_at(
    program: &Program,
    results: &compile::Results,
    file: &Path,
    line: usize,
    column: usize,
) -> Option<Named> {
    let modules = program.modules.as_slice();
    let holds_file = |id: &&ModuleId| Path::new(&modules[id.index()].ast.file.path) == file;
    let &module = program.order.iter().find(holds_file)?;
    let loaded = &modules[module.index()];
    let offset = loaded.ast.file.utf16_offset(line, column) as u32;
    // A cursor right after a word is on it.
    let holds = |span: Span| span.start <= offset && offset <= span.end;
    let in_module = |by: check::Checking| by.definition().module == module;
    let at_fact = (results.facts())
        .filter(|&(by, fact)| in_module(by) && holds(fact.span))
        .find_map(|(by, fact)| named(by, fact));
    at_fact.or_else(|| {
        let mut entries = loaded.declarations.in_order();
        let (index, _) = entries.find(|(_, entry)| holds(entry.name.span))?;
        Some(Named::Declaration(DefId { module, index }))
    })
}

/// Every place `target` is written, by `results`' kept facts and a
/// declaration's own name, ordered by file and place.
fn places_of<'p>(
    program: &'p Program,
    results: &compile::Results,
    target: Named,
) -> Vec<(&'p Arc<SourceFile>, Span)> {
    let modules = program.modules.as_slice();
    let file_of = |module: ModuleId| &modules[module.index()].ast.file;
    let used = (results.facts())
        .filter(|&(by, fact)| named(by, fact) == Some(target))
        .map(|(by, fact)| (by.definition().module, fact.span));
    // A declaration's own name is not a fact: its check names what it declares.
    let name = match target {
        Named::Declaration(definition) => (modules[definition.module.index()].declarations)
            .get(definition.index)
            .map(|entry| (definition.module, entry.name.span)),
        Named::Member { .. } | Named::Local { .. } => None,
    };
    let mut places: Vec<(ModuleId, Span)> = used.chain(name).collect();
    places.sort_by_key(|&(module, span)| (file_of(module).path.clone(), span.start, span.end));
    places.dedup();
    (places.into_iter())
        .map(|(module, span)| (file_of(module), span))
        .collect()
}

/// Suggestions at one source position and the text they replace.
pub struct Completions<'p> {
    pub file: &'p SourceFile,
    pub word: Span,
    pub items: Vec<Completion<'p>>,
}

/// A name completion offers, with what it is.
pub struct Completion<'p> {
    /// Borrowed from the source, or made for a name none writes: a tuple's
    /// part, `0`.
    pub name: Cow<'p, str>,
    pub kind: NameKind,
    /// How it is declared, on one line, as Peeper text holding the name:
    /// `fn Add(a: i32) -> i32`, `mut total: i64`, `struct Spot`. `None`
    /// for a name no declaration declares, as `len` or `i32`.
    pub declared: Option<String>,
    pub snippet: Option<CallSnippet>,
}

/// An editable call in the snippet syntax shared by LSP clients and Monaco.
pub struct CallSnippet {
    pub text: String,
    /// Earlier start and matching filter text when replacing the separator too.
    pub prefix: Option<(u32, String)>,
}

/// What a name completion offers stands for, as an editor groups names.
/// Worked out only in `Found::described`, from what the compiler records
/// (`editor_facts::FactKind`, `entries::EntryKind`); a driver renames it to its
/// protocol's kind and decides nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameKind {
    Function,
    Method, // a function taking `self`
    Field,
    EnumCase,
    Variable,
    Constant,
    Type, // a struct, an alias or a built-in type
    Interface,
    Enum,
    Module,
    TypeParameter,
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
    include_arguments: bool,
) -> Option<Completions<'p>> {
    checks_at(programs, file, line, column, target)
        .next()?
        .completion(include_arguments)
}

/// What the check of the declaration at a place in one program found.
struct Found<'p> {
    program: &'p Program,
    module: ModuleId,
    offset: u32,                // the place, in the module's text
    declaration: Option<DefId>, // the one holding the place, checked
    tables: Tables,
    session: Session<'p>,
    body: thir::Body, // the checked function's; empty for another declaration
    facts: Vec<editor_facts::Fact>,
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
        let holds_file = |id: &&ModuleId| Path::new(&modules[id.index()].ast.file.path) == file;
        let module = *program.order.iter().find(holds_file)?;
        let file = &modules[module.index()].ast.file;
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
fn name_at(checks: &[Found<'_>]) -> Option<(usize, editor_facts::Fact)> {
    let holds: [fn(Span, u32) -> bool; 2] = [
        |span, offset| span.start <= offset && offset < span.end,
        |span, offset| span.end == offset,
    ];
    holds.into_iter().find_map(|holds| {
        checks.iter().enumerate().find_map(|(index, found)| {
            let fact = found.name_holding(|span| holds(span, found.offset))?;
            Some((index, fact))
        })
    })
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
        let types = semantic_types::Types::new(target);
        let mut tables = Tables::new(modules, types, true);
        let mut session = Session::new(modules, false);
        let mut checker = Checker::new(modules, &mut tables, &mut session);
        checker.begin_module(module);
        if program.checkable {
            checker.declare_types(module);
        }
        let mut body = thir::Body::default();
        let declarations = modules[module.index()].declarations.in_order();
        let declared = declarations
            .map(|(slot, entry)| (slot, entry.declaration))
            .find(|&(_, declaration)| {
                let span = tree.decls.span(declaration);
                span.start <= offset && offset <= span.end
            });
        let declaration = declared.map(|(slot, _)| DefId {
            module,
            index: slot,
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
                        let signature = checker.function_type(definition, name);
                        // Without a checked body, no local its names stand
                        // for is declared (`other_facts`).
                        if checker.check_body(function, signature, name, &mut body) {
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
            program,
            module,
            offset,
            declaration,
            tables,
            session,
            body,
            facts,
        }
    }

    /// A checker over this check's tables.
    fn checker(&mut self) -> Checker<'_, 'p> {
        Checker::new(&self.program.modules, &mut self.tables, &mut self.session)
    }

    fn module(&self) -> &'p Module {
        &self.program.modules[self.module.index()]
    }

    /// The text of `ty`, a type of the module's table; `None` for one the
    /// check did not find, as after an error.
    fn known_type(&self, ty: semantic_types::TypeId) -> Option<String> {
        (ty != semantic_types::TypeId::INVALID)
            .then(|| model::program::type_text(&self.program.modules, &self.tables.types, ty))
    }

    /// The first name whose span `holds`, with what it stands for, a local's
    /// use giving the local where it is declared; else the name of one of
    /// the module's declarations.
    fn name_holding(&self, holds: impl Fn(Span) -> bool) -> Option<editor_facts::Fact> {
        let mut names = (self.facts.iter()).filter(|fact| {
            !matches!(
                fact.kind,
                editor_facts::FactKind::Literal(_)
                    | editor_facts::FactKind::PathType(_)
                    | editor_facts::FactKind::Part(_)
            ) && holds(fact.span)
        });
        if let Some(name) = names.next() {
            let span = match name.kind {
                editor_facts::FactKind::Name(thir::Symbol::Local(local)) => {
                    self.body.declared_at(local)
                }
                _ => name.span,
            };
            return Some(editor_facts::Fact {
                span,
                kind: name.kind,
            });
        }
        let tree = &self.module().ast;
        let mut declarations = self.module().declarations.in_order();
        let (slot, entry) =
            declarations.find(|&(_, entry)| holds(tree.decls[entry.declaration].name().span))?;
        let declaration = entry.declaration;
        let definition = DefId {
            module: self.module,
            index: slot,
        };
        Some(editor_facts::Fact {
            span: tree.decls[declaration].name().span,
            kind: editor_facts::FactKind::Name(thir::Symbol::declared(
                &self.program.modules,
                definition,
            )),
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
        let fact = self.facts.iter().find(|fact| fact.span == token.span);
        // A tuple's part, `t.0`, is written as a number but is none.
        if let Some(&editor_facts::Fact {
            kind: editor_facts::FactKind::Part(ty),
            ..
        }) = fact
        {
            let ty = model::program::type_text(&self.program.modules, &self.tables.types, ty);
            let written = tree.file.slice(token.span);
            return Some(format!("```peeper\n{written}: {ty}\n```\n"));
        }
        let doc = token.kind.doc()?;
        // A literal shows the type its check gave it; `self`, which is a
        // variable, its binding.
        let text = token.kind.text();
        let shown = match fact.map(|fact| fact.kind) {
            Some(editor_facts::FactKind::Literal(ty)) => {
                model::program::type_text(&self.program.modules, &self.tables.types, ty)
            }
            Some(editor_facts::FactKind::Name(thir::Symbol::Local(thir::Local::Variable(
                variable,
            )))) => {
                let variable = &self.body.variables[variable];
                binding(
                    variable.mutable,
                    text,
                    self.known_type(variable.ty).as_deref(),
                )
            }
            Some(editor_facts::FactKind::Parameter { ty, mutable }) => {
                binding(mutable, text, self.known_type(ty).as_deref())
            }
            _ => text.to_string(),
        };
        Some(markdown::doc_hover(&shown, doc))
    }

    /// Where the resolved name is declared, without asking for its value or type.
    fn definition_of(&self, fact: editor_facts::Fact) -> Option<(&'p Arc<SourceFile>, Span)> {
        match fact.kind {
            editor_facts::FactKind::Name(thir::Symbol::Local(_))
            | editor_facts::FactKind::Parameter { .. } => {
                Some((&self.module().ast.file, fact.span))
            }
            editor_facts::FactKind::Name(thir::Symbol::Case { .. }) => {
                unreachable!("a case's fact is a member (`FactKind::named`)")
            }
            editor_facts::FactKind::Name(thir::Symbol::TypeArgument { declared, .. }) => {
                Some((&self.module().ast.file, declared))
            }
            editor_facts::FactKind::Name(
                thir::Symbol::Function(definition)
                | thir::Symbol::Constant(definition)
                | thir::Symbol::Type(definition),
            )
            | editor_facts::FactKind::Copy {
                function: DeclarationCopy { definition, .. },
                ..
            } => {
                let (name, file) = model::program::declared_name(&self.program.modules, definition);
                Some((file, name.span))
            }
            editor_facts::FactKind::Member { owner, place } => {
                let tree = &self.program.modules[owner.module.index()].ast;
                let name = match member(&self.program.modules, owner, place)? {
                    Member::Field(field) => tree.children.fields[field].name,
                    Member::Method(method) => tree.decls[method].name(),
                    Member::Case(case) => tree.children.variants[case].name,
                };
                Some((&tree.file, name.span))
            }
            editor_facts::FactKind::Name(thir::Symbol::Module(import)) => {
                let imported = import.resolve(&self.program.modules).module;
                Some((
                    &self.program.modules[imported.index()].ast.file,
                    Span::at(0),
                ))
            }
            editor_facts::FactKind::Name(thir::Symbol::Builtin(_)) => None,
            editor_facts::FactKind::Literal(_)
            | editor_facts::FactKind::PathType(_)
            | editor_facts::FactKind::Part(_) => {
                unreachable!("`name_at` gives only names")
            }
        }
    }

    /// Hover details for a resolved name, including a constant's value when known.
    fn name_hover(&mut self, fact: editor_facts::Fact) -> Option<String> {
        let editor_facts::Fact { span, kind } = fact;
        let modules = self.program.modules.as_slice();
        let module = self.module();
        match kind {
            editor_facts::FactKind::Name(thir::Symbol::Case { .. }) => {
                unreachable!("a case's fact is a member (`FactKind::named`)")
            }
            editor_facts::FactKind::Name(thir::Symbol::Local(thir::Local::Variable(variable))) => {
                let variable = &self.body.variables[variable];
                let ty = self.known_type(variable.ty);
                Some(self.binding_hover(variable.mutable, span, ty.as_deref()))
            }
            editor_facts::FactKind::Parameter { ty, mutable } => {
                let ty = self.known_type(ty);
                Some(self.binding_hover(mutable, span, ty.as_deref()))
            }
            editor_facts::FactKind::Name(thir::Symbol::Local(thir::Local::Constant(constant))) => {
                let text = match &self.body.constants[constant].value {
                    Some(semantic_types::CheckedConstant::Known(constant)) => Some(
                        markdown::ConstantText::new(modules, constant, &self.tables.types),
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
                Some(hover)
            }
            editor_facts::FactKind::Member { owner, place } => {
                let declared_in = &modules[owner.module.index()];
                let tree = &declared_in.ast;
                let path = &declared_in.path;
                Some(match member(modules, owner, place)? {
                    Member::Field(field) => {
                        let declared = tree.children.fields[field].name.span;
                        let shown = tree.file.slice(tree.children.fields.span(field));
                        markdown::hover_text(&tree.file, path, declared, shown, None, None)
                    }
                    Member::Method(method) => {
                        let elsewhere = declared_in.path != module.path;
                        markdown::declaration_hover(tree, method, path, None, None, elsewhere)
                    }
                    Member::Case(case) => {
                        let declared = tree.children.variants[case].name.span;
                        let shown = tree.file.slice(tree.children.variants.span(case));
                        markdown::hover_text(&tree.file, path, declared, shown, None, None)
                    }
                })
            }
            editor_facts::FactKind::Name(
                thir::Symbol::Function(definition)
                | thir::Symbol::Constant(definition)
                | thir::Symbol::Type(definition),
            ) => Some(self.declared_hover(definition, None)),
            editor_facts::FactKind::Copy { function, ty } => {
                let copy = markdown::copy_signature(modules, function, ty, &self.tables.types);
                Some(self.declared_hover(function.definition, Some(&copy)))
            }
            editor_facts::FactKind::Name(thir::Symbol::TypeArgument { declared, .. }) => {
                // Only a copy knows its type.
                Some(self.binding_hover(false, declared, Some("type")))
            }
            editor_facts::FactKind::Name(thir::Symbol::Module(import)) => {
                let written = self.written_import(import);
                Some(format!("```peeper\n{written}\n```\n"))
            }
            editor_facts::FactKind::Name(thir::Symbol::Builtin(_)) => {
                unreachable!("`hover` answers a built-in name from its docs")
            }
            editor_facts::FactKind::Literal(_)
            | editor_facts::FactKind::PathType(_)
            | editor_facts::FactKind::Part(_) => {
                unreachable!("`name_at` gives only names")
            }
        }
    }

    /// The resolved import as written, on one line: `import "app:utils" as u`.
    fn written_import(&self, import: ImportId) -> String {
        let tree = &self.program.modules[import.importer.index()].ast;
        let written = import
            .resolve(&self.program.modules)
            .kind
            .declaration(tree)
            .expect("a module's name is brought in by a written import");
        one_line(&tree.file, written.span)
    }

    /// Hover for a binding declared at `declared` in the current module.
    fn binding_hover(&self, mutable: bool, declared: Span, ty: Option<&str>) -> String {
        let module = self.module();
        let file = &module.ast.file;
        let binding = binding(mutable, file.slice(declared), ty);
        markdown::hover_text(file, &module.path, declared, &binding, None, None)
    }

    /// Hover for a module declaration, with a constant's evaluated value
    /// or the specialized signature at a call site when available. A
    /// program that cannot be checked evaluates nothing: in an import
    /// cycle a constant would read a module its own is not after.
    fn declared_hover(&mut self, definition: DefId, copy: Option<&str>) -> String {
        let modules = self.program.modules.as_slice();
        let declared_in = &modules[definition.module.index()];
        let tree = &declared_in.ast;
        let declaration = declared_in.declarations.entry(definition.index).declaration;
        let declared = tree.decls[declaration].name().span;
        let constant = match tree.decls[declaration] {
            ast::Decl::Const { .. } if self.program.checkable => {
                self.checker().constant(definition, declared)
            }
            _ => None,
        };
        let constant = (constant.as_ref())
            .map(|constant| markdown::ConstantText::new(modules, constant, &self.tables.types));
        let elsewhere = declared_in.path != self.module().path;
        markdown::declaration_hover(
            tree,
            declaration,
            &declared_in.path,
            constant.as_ref(),
            copy,
            elsewhere,
        )
    }
}

/// A member of a type declaration, as `tree` writes it.
enum Member {
    Field(Id<ast::Field>),
    Method(Id<ast::Decl>), // of an interface
    Case(Id<ast::Variant>),
}

/// The member at `place` of the type declaration `owner` of `modules`
/// (`editor_facts::FactKind::Member`); `None` past its last.
fn member(modules: &[Module], owner: DefId, place: u32) -> Option<Member> {
    let tree = &modules[owner.module.index()].ast;
    let &ast::Decl::Type(written) = model::program::declaration(modules, owner) else {
        unreachable!("a member's owner is a type declaration")
    };
    let lists = &tree.children.lists;
    match tree.types[written.ty] {
        ast::Type::Struct { fields } => lists.items(fields).nth(place as usize).map(Member::Field),
        ast::Type::Interface { methods } => {
            lists.items(methods).nth(place as usize).map(Member::Method)
        }
        ast::Type::Enum { variants } => lists.items(variants).nth(place as usize).map(Member::Case),
        _ => unreachable!("only a struct, an interface or an enum has members"),
    }
}

/// The part of `declaration` of `tree` that names it and gives its type,
/// as hover and completion show it: a function up to its body, a constant
/// up to its value, a type up to its members; else all of it.
fn head(tree: &ast::Tree, declaration: Id<ast::Decl>) -> Span {
    let span = tree.decls.span(declaration);
    let end = match tree.decls[declaration] {
        ast::Decl::Function(function) => function
            .body
            .map_or(span.end, |body| tree.blocks.span(body).start),
        ast::Decl::Const {
            value: Some(value), ..
        } => tree.exprs.span(value).start,
        ast::Decl::Type(declared) => tree.types.span(declared.ty).start,
        _ => span.end,
    };
    Span {
        start: span.start,
        end,
    }
}

/// What `file` holds at `span`, on one line, from its tokens: one space
/// where white space or a comment parts two, but none after `(` or before
/// `)`; a `,` before `)` and a last `;` or `=` are left out.
fn one_line(file: &SourceFile, span: Span) -> String {
    let part = Arc::new(SourceFile::new(file.path.as_str(), file.slice(span)));
    let (mut tokens, _) = lexer::scan(&part);
    tokens.retain(|token| !matches!(token.kind, TokenKind::Eof | TokenKind::DocComment));
    let ending = tokens.last().map(|last| last.kind);
    if matches!(ending, Some(TokenKind::Semicolon | TokenKind::Assign)) {
        tokens.pop();
    }
    let mut line = String::new();
    let mut previous: Option<token::Token> = None;
    for (index, &token) in tokens.iter().enumerate() {
        let next = tokens.get(index + 1).map(|next| next.kind);
        if token.kind == TokenKind::Comma && next == Some(TokenKind::RightParen) {
            continue;
        }
        if let Some(previous) = previous
            && previous.span.end < token.span.start
            && previous.kind != TokenKind::LeftParen
            && token.kind != TokenKind::RightParen
        {
            line.push(' ');
        }
        line.push_str(part.slice(token.span));
        previous = Some(token);
    }
    line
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

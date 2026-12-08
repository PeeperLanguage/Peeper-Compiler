//! What the check of each of a module's declarations found, by its slot,
//! and asking for it: each module-scope declaration is checked once, the
//! first time anything asks, as its own module's work. Its results are in
//! the compile's one type table, so any module reads them as they are.

use ids::ConstArguments;
use ids::DeclarationCopy;
use ids::DefId;
use ids::ModuleId;
use model::editor_facts::FactKind;
use model::entries;
use model::semantic_types;
use model::thir::Symbol;
use source::Span;

use crate::Checker;
use crate::Checking;
use crate::Frame;
use crate::State;

/// What the check of each top-level declaration of a module found, by its
/// slot (`Checker::check_once`). A list holds a slot for each; a slot whose
/// declaration's kind it does not hold stays `NotStarted`.
pub(crate) struct Found {
    /// Each type declaration, alias and function: the type it declares
    /// (`check_type_declaration`), or the function's type (`check_function`).
    declared_types: Vec<State<semantic_types::TypeId>>,
    /// Each module constant: its type and value, `None` when it had an error
    /// (`check_constant`).
    constants: Vec<State<Option<semantic_types::Constant>>>,
}

impl Found {
    /// Nothing found yet of a module of `declarations` slots.
    pub(crate) fn new(declarations: usize) -> Found {
        Found {
            declared_types: vec![State::NotStarted; declarations],
            constants: vec![State::NotStarted; declarations],
        }
    }

    /// Takes the type or constant `previous` found in `index`, for a result
    /// a later compile reuses (`Checker::reuse_result`).
    pub(crate) fn reuse_slot(&mut self, previous: &Found, index: u32) {
        let index = index as usize;
        self.declared_types[index] = previous.declared_types[index].clone();
        self.constants[index] = previous.constants[index].clone();
    }

    fn checked_type(&self, index: u32) -> Option<semantic_types::TypeId> {
        match self.declared_types[index as usize] {
            State::Done(ty) => Some(ty),
            State::NotStarted => None,
        }
    }
}

/// A result of a declaration's check, which may name a type
/// (`Checker::check_once`).
trait NamesType {
    fn named_type(&self) -> Option<semantic_types::TypeId>;
}

impl NamesType for semantic_types::TypeId {
    fn named_type(&self) -> Option<semantic_types::TypeId> {
        Some(*self)
    }
}

impl NamesType for Option<semantic_types::Constant> {
    // A constant's value names no type; its type does.
    fn named_type(&self) -> Option<semantic_types::TypeId> {
        self.as_ref().map(|constant| constant.ty)
    }
}

impl crate::ModuleChecks {
    /// A declaration's checked type, in the type table its compile kept.
    pub fn declaration_type(&self, index: u32) -> Option<semantic_types::TypeId> {
        self.found.checked_type(index)
    }
}

impl Checker<'_, '_> {
    /// The type the type declaration or alias `definition` declares
    /// (`check_type_declaration`), named at `used_at`.
    pub fn declared_type(&mut self, definition: DefId, used_at: Span) -> semantic_types::TypeId {
        self.check_once(
            definition,
            used_at,
            |found| &mut found.declared_types,
            semantic_types::TypeId::INVALID,
            Checker::check_type_declaration,
        )
    }

    /// The type of the function or method `definition` (`check_function`),
    /// named at `used_at`.
    pub fn function_type(&mut self, definition: DefId, used_at: Span) -> semantic_types::TypeId {
        self.check_once(
            definition,
            used_at,
            |found| &mut found.declared_types,
            semantic_types::TypeId::INVALID,
            |checker, definition| checker.check_function(definition, true),
        )
    }

    /// The type and value of the constant `definition`, named at `used_at`;
    /// `None` when it had an error (`check_constant`).
    pub fn constant(
        &mut self,
        definition: DefId,
        used_at: Span,
    ) -> Option<semantic_types::Constant> {
        self.check_once(
            definition,
            used_at,
            |found| &mut found.constants,
            None,
            Checker::check_constant,
        )
    }

    /// The type the check of `definition` found; `None` before its check,
    /// or for a declaration of none.
    pub(crate) fn checked_type(&self, definition: DefId) -> Option<semantic_types::TypeId> {
        self.tables.module_checks[definition.module.index()]
            .found
            .checked_type(definition.index)
    }

    /// The constant `definition`, once checked without an error.
    pub(crate) fn checked_constant(&self, definition: DefId) -> Option<&semantic_types::Constant> {
        let found = &self.tables.module_checks[definition.module.index()].found;
        match &found.constants[definition.index as usize] {
            State::Done(constant) => constant.as_ref(),
            State::NotStarted => None,
        }
    }

    /// The result of `definition`, named at `used_at`, in `results`: the
    /// one already found, `on_cycle` when it is asked for while its check
    /// runs (a cycle, reported), or else what `check` finds as the
    /// declaration's own result (`Checking::Declaration`), kept for the next
    /// ask, after its attributes are checked. The result that asks reads
    /// what the result's type reaches.
    fn check_once<T: Clone + NamesType>(
        &mut self,
        definition: DefId,
        used_at: Span,
        results: for<'m> fn(&'m mut Found) -> &'m mut Vec<State<T>>,
        on_cycle: T,
        check: fn(&mut Self, DefId) -> T,
    ) -> T {
        self.read_declaration(definition);
        let (module, index) = (definition.module.index(), definition.index as usize);
        if let State::Done(result) = &results(&mut self.tables.module_checks[module].found)[index] {
            let result = result.clone();
            self.read_types(result.named_type());
            return result;
        }
        let mut frames = self.tables.stack.iter();
        if let Some(start) = frames.position(|frame| frame.definition == definition) {
            self.report_cycle(start, used_at);
            return on_cycle;
        }
        let own = DeclarationCopy {
            definition,
            arguments: ConstArguments::NONE,
        };
        self.tables.begin_result(Checking::Declaration(own));
        let arguments = self.own_arguments(definition);
        let frame = Frame {
            definition,
            arguments,
            used_at,
            records_facts: true,
        };
        // A type parameter's name where it is declared means what its uses
        // do (`resolve_global`).
        let parameters = model::program::entry(self.modules, definition)
            .copy_parameters
            .iter()
            .copied();
        let given = parameters.zip(self.tables.types.arguments(arguments));
        let type_parameters: Vec<(Span, semantic_types::TypeId)> = given
            .filter_map(|(declared, given)| match (declared, given) {
                (Some(declared), &semantic_types::ConstArgument::Type(ty)) => Some((declared, ty)),
                _ => None,
            })
            .collect();
        // A long chain of declarations, each asking for the next, is a deep
        // recursion here.
        let result = source::grow_stack(|| {
            self.in_frame(frame, |checker| {
                for (declared, ty) in type_parameters {
                    let symbol = Symbol::TypeArgument { ty, declared };
                    checker.record(declared, FactKind::Name(symbol));
                }
                checker.check_attributes(definition);
                check(checker, definition)
            })
        });
        self.tables.end_result();
        let checks = &mut self.tables.module_checks[module];
        results(&mut checks.found)[index] = State::Done(result.clone());
        self.read_types(result.named_type());
        result
    }

    /// Records that the result being built read the declaration of each
    /// declared type that `ty` reaches: in its parts, its fields and its
    /// signatures, through pointers too. A change to any of them checks the
    /// result again.
    pub(crate) fn read_types(&mut self, ty: Option<semantic_types::TypeId>) {
        let Some(by) = self.tables.building() else {
            return;
        };
        let mut pending: Vec<semantic_types::TypeId> = ty.into_iter().collect();
        while let Some(ty) = pending.pop() {
            let module = self.tables.result_module(by).index();
            let work = &mut self.tables.work[module];
            if !work.read_types.insert((by, ty)) {
                continue;
            }
            let definition = match self.tables.types.written(ty) {
                &semantic_types::Type::Alias { definition, .. } => Some(definition),
                written => written.definition(),
            };
            if let Some(definition) = definition {
                self.read_declaration(definition);
            }
            pending.extend(self.tables.types.reached(ty));
        }
    }

    /// Makes `module` the one being compiled: a copy made between its
    /// results is its own.
    pub fn begin_module(&mut self, module: ModuleId) {
        self.tables.compiling = module;
    }

    /// Checks each type declaration and alias of `module`. A `*T` only
    /// names `T`, so a module's structs are complete before any body or
    /// constant goes through a pointer to one; naming a type checks nothing,
    /// so a value of a type not checked yet would have the placeholder
    /// `Type::Named`.
    pub fn declare_types(&mut self, module: ModuleId) {
        let modules = self.modules;
        for (slot, entry) in modules[module.index()].declarations.in_order() {
            if entry.is_type() || matches!(entry.kind, entries::EntryKind::Alias) {
                let definition = DefId {
                    module,
                    index: slot,
                };
                self.declared_type(definition, entry.name.span);
            }
        }
    }
}

impl crate::Tables {
    /// What checking each module found, by module id, and the compile's
    /// type table their results are in, which a compile that reuses them
    /// starts from (`Checker::group_holds`).
    pub fn into_checks_and_types(self) -> (Vec<crate::ModuleChecks>, semantic_types::Types) {
        (self.module_checks, self.types)
    }
}

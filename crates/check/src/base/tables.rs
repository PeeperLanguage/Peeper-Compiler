//! Type tables: each module is checked in a table of its own, and a copy,
//! or a body built to run at compile time, in the table of the module it is
//! made for. A table's numbers mean nothing in another, so what the check of
//! a module's declaration found is kept here, in its numbers, beside its
//! table, and leaves it only by what it is (`bring_in`): no other file can
//! read either.

use lower::TableDebugTypes;
use model::ConstArguments;
use model::DeclarationCopy;
use model::DefId;
use model::ModuleId;
use model::editor_facts::FactKind;
use model::entries;
use model::semantic_types;
use model::thir::Symbol;
use source::Span;

use crate::Checker;
use crate::State;
use crate::TableWork;

/// One module's type table: its types, and what checking keeps by their
/// numbers.
struct Table {
    types: semantic_types::Types,
    debug_types: TableDebugTypes,
    table_work: TableWork,
}

/// A module's type table while another's is in use, and what the check of
/// each of its declarations found, in its numbers (`Checker::check_once`).
/// A list holds a slot for each top-level declaration, by its place; a slot
/// whose declaration's kind it does not hold stays `NotStarted`.
pub(crate) struct OwnTable {
    parked: Option<Table>, // `None` while it is in use, and before its first use
    /// Each type declaration, alias and function: the type it declares
    /// (`check_type_declaration`), or the function's type (`check_function`).
    declared_types: Vec<State<semantic_types::TypeId>>,
    /// Each module constant: its type and value, `None` when it had an error
    /// (`check_constant`).
    constants: Vec<State<Option<semantic_types::Constant>>>,
}

impl OwnTable {
    /// Nothing found yet of a module of `declarations` declarations.
    pub(crate) fn new(declarations: usize) -> OwnTable {
        OwnTable {
            parked: None,
            declared_types: vec![State::NotStarted; declarations],
            constants: vec![State::NotStarted; declarations],
        }
    }

    fn checked_type(&self, index: u32) -> Option<semantic_types::TypeId> {
        match self.declared_types[index as usize] {
            State::Done(ty) => Some(ty),
            State::NotStarted => None,
        }
    }
}

impl crate::ModuleChecks {
    /// A declaration's checked type and the table that owns it. Reuse may
    /// discard that table and its checked declarations when a module moves.
    pub fn declaration_type(
        &self,
        index: u32,
    ) -> Option<(&semantic_types::Types, semantic_types::TypeId)> {
        let table = self.own_table.parked.as_ref()?;
        Some((&table.types, self.own_table.checked_type(index)?))
    }
}

impl Table {
    /// `types`, with nothing yet kept by their numbers: a new table, or one
    /// kept between compiles, which keep only its types.
    fn holding(types: semantic_types::Types) -> Table {
        Table {
            types,
            debug_types: TableDebugTypes::default(),
            table_work: TableWork::default(),
        }
    }
}

/// What the check of a declaration finds, in the numbers of its module's
/// table (`Checker::check_once`).
trait CheckResult {
    /// The same result in the table in use, found in `from`'s.
    fn brought_in(self, checker: &mut Checker, from: ModuleId, used_at: Span) -> Self;
}

impl CheckResult for semantic_types::TypeId {
    fn brought_in(self, checker: &mut Checker, from: ModuleId, used_at: Span) -> Self {
        checker.bring_in(from, self, used_at)
    }
}

impl CheckResult for Option<semantic_types::Constant> {
    fn brought_in(self, checker: &mut Checker, from: ModuleId, used_at: Span) -> Self {
        self.map(|constant| semantic_types::Constant {
            ty: checker.bring_in(from, constant.ty, used_at),
            ..constant
        })
    }
}

impl Checker<'_> {
    /// The type the type declaration or alias `definition` declares
    /// (`check_type_declaration`), named at `used_at`.
    pub fn declared_type(&mut self, definition: DefId, used_at: Span) -> semantic_types::TypeId {
        self.check_once(
            definition,
            used_at,
            |own| &mut own.declared_types,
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
            |own| &mut own.declared_types,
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
            |own| &mut own.constants,
            None,
            Checker::check_constant,
        )
    }

    /// The type the check of `definition`, of the module whose table is in
    /// use, found; `None` before its check, or for a declaration of none.
    pub(crate) fn checked_type(&self, definition: DefId) -> Option<semantic_types::TypeId> {
        debug_assert_eq!(
            definition.module, self.table,
            "a result of the table in use"
        );
        self.module_checks[definition.module.index()]
            .own_table
            .checked_type(definition.index)
    }

    /// The constant `definition`, of the module whose table is in use, once
    /// checked without an error.
    pub(crate) fn checked_constant(&self, definition: DefId) -> Option<&semantic_types::Constant> {
        debug_assert_eq!(
            definition.module, self.table,
            "a result of the table in use"
        );
        let own = &self.module_checks[definition.module.index()].own_table;
        match &own.constants[definition.index as usize] {
            State::Done(constant) => constant.as_ref(),
            State::NotStarted => None,
        }
    }

    /// The result of `definition`, named at `used_at`, in `results`, in the
    /// table in use: the one already found, `on_cycle` when it is asked for
    /// while its check runs (a cycle, reported), or else what `check` finds
    /// in its module, with its module's table in use, kept for the next ask,
    /// after its attributes are checked.
    fn check_once<T: Clone + CheckResult>(
        &mut self,
        definition: DefId,
        used_at: Span,
        results: for<'m> fn(&'m mut OwnTable) -> &'m mut Vec<State<T>>,
        on_cycle: T,
        check: fn(&mut Self, DefId) -> T,
    ) -> T {
        self.read_declaration(definition);
        let (module, index) = (definition.module.index(), definition.index as usize);
        let own = &mut self.module_checks[module].own_table;
        if let State::Done(result) = &results(own)[index] {
            let result = result.clone();
            return result.brought_in(self, definition.module, used_at);
        }
        let mut frames = self.stack.iter();
        if let Some(start) = frames.position(|frame| frame.definition == definition) {
            self.report_cycle(start, used_at);
            return on_cycle;
        }
        let asker = self.table;
        let reported = self.module_checks[module].diagnostics.len();
        self.use_table(definition.module);
        let arguments = self.own_arguments(definition);
        let frame = self.frame(definition, arguments, used_at, true);
        // A type parameter's name where it is declared means what its uses
        // do (`resolve_global`).
        let parameters = model::program::entry(self.modules, definition)
            .copy_parameters
            .iter()
            .copied();
        let given = parameters.zip(self.types.arguments(arguments));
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
        self.use_table(asker);
        let checks = &mut self.module_checks[module];
        // A reused module's diagnostics are those of the check it was
        // reused from, which found these too.
        if checks.reused {
            checks.diagnostics.truncate(reported);
        }
        results(&mut checks.own_table)[index] = State::Done(result.clone());
        result.brought_in(self, definition.module, used_at)
    }

    /// Puts `module`'s table in use, made now if it has none, and parks the
    /// one in use with its module.
    pub fn use_table(&mut self, module: ModuleId) {
        if module == self.table {
            return;
        }
        let pointer_bits = self.target.pointer_bits;
        let next = (self.module_checks[module.index()].own_table.parked.take())
            .unwrap_or_else(|| Table::holding(semantic_types::Types::new(pointer_bits)));
        let parked = Table {
            types: std::mem::replace(&mut self.types, next.types),
            debug_types: std::mem::replace(&mut self.debug_types, next.debug_types),
            table_work: std::mem::replace(&mut self.table_work, next.table_work),
        };
        self.module_checks[self.table.index()].own_table.parked = Some(parked);
        self.table = module;
    }

    /// Checks each type declaration and alias of `module`, whose table is in
    /// use. A `*T` only names `T`, so a module's structs are complete before
    /// any body or constant goes through a pointer to one; naming a type
    /// checks nothing, so a value of a type not checked yet would have the
    /// placeholder `Type::Named`.
    pub fn declare_types(&mut self, module: ModuleId) {
        let modules = self.modules;
        for (index, entry) in modules[module.index()].entries.iter().enumerate() {
            if entry.is_type() || matches!(entry.kind, entries::EntryKind::Alias) {
                let definition = DefId {
                    module,
                    index: index as u32,
                };
                self.declared_type(definition, entry.name.span);
            }
        }
    }

    /// Puts the table `module` was just given (`Checker::reuse`) in use
    /// when its own is: the first module's is from the start, still empty.
    pub(crate) fn reuse_table(&mut self, module: ModuleId) {
        let own = &mut self.module_checks[module.index()].own_table;
        if module == self.table
            && let Some(kept) = own.parked.take()
        {
            self.types = kept.types;
        }
    }

    /// What checking each module found, in the program's order, to give a
    /// compile that may reuse it (`Checker::reuse`): its table keeps only
    /// its types.
    pub fn into_module_checks(mut self) -> Vec<crate::ModuleChecks> {
        let in_use = Table::holding(self.types);
        self.module_checks[self.table.index()].own_table.parked = Some(in_use);
        let kept = self.module_checks.into_iter().map(|mut checks| {
            let own = &mut checks.own_table;
            own.parked = own.parked.take().map(|table| Table::holding(table.types));
            checks
        });
        kept.collect()
    }

    /// The types of `module`'s table, which is not in use.
    fn parked_types(&self, module: ModuleId) -> &semantic_types::Types {
        let own = &self.module_checks[module.index()].own_table;
        &own.parked
            .as_ref()
            .expect("a table not in use is parked")
            .types
    }

    /// The type `ty` of `from`'s table in the table in use, asked for at
    /// `used_at`: the same type, by its declarations and parts. A copy of a
    /// generic type is made again here (`copy_type`), as a use here would
    /// make it; another declared type is defined here as it is there, which
    /// its module's check has finished.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    fn bring_in(
        &mut self,
        from: ModuleId,
        ty: semantic_types::TypeId,
        used_at: Span,
    ) -> semantic_types::TypeId {
        if from == self.table || self.types.is_fixed(ty) {
            return ty;
        }
        if let Some(&brought) = self.table_work.brought.get(&(from, ty)) {
            return brought;
        }
        if let Some(definition) = self.parked_types(from).written(ty).definition() {
            self.read_declaration(definition);
        }
        let source = self.parked_types(from);
        let is_copy =
            |arguments| arguments != ConstArguments::NONE && !source.arguments_open(arguments);
        let brought = match source.written(ty).clone() {
            semantic_types::Type::Struct {
                definition,
                arguments,
                ..
            } if is_copy(arguments) => {
                let arguments = self.bring_in_arguments(from, arguments, used_at);
                let copy = DeclarationCopy {
                    definition,
                    arguments,
                };
                self.copy_type(copy, used_at)
            }
            // A declared name, not yet a struct here either: a copy made
            // only where it is needed, a type not checked yet, or one whose
            // check had an error. Not kept in `brought`: once checked, in
            // place, it is brought in whole, giving the same id its full
            // type.
            semantic_types::Type::Named {
                definition,
                arguments,
            } => {
                let arguments = self.bring_in_arguments(from, arguments, used_at);
                return self.types.intern(semantic_types::Type::Named {
                    definition,
                    arguments,
                });
            }
            semantic_types::Type::Struct {
                definition,
                arguments,
                fields,
                internals,
            } => {
                let arguments = self.bring_in_arguments(from, arguments, used_at);
                let named = self.types.intern(semantic_types::Type::Named {
                    definition,
                    arguments,
                });
                self.table_work.brought.insert((from, ty), named);
                // The same struct may come from two tables, as `Node` from
                // its module's and in a type another module brought in.
                if !matches!(self.types[named], semantic_types::Type::Named { .. }) {
                    return named;
                }
                let fields = (fields.iter())
                    .map(|&field| self.bring_in(from, field, used_at))
                    .collect();
                let layout = (
                    internals.offsets.into_vec(),
                    internals.size,
                    internals.align,
                );
                self.types.define_struct(named, fields, layout);
                named
            }
            semantic_types::Type::Interface {
                definition,
                methods,
            } => {
                let named = self.types.intern(semantic_types::Type::Named {
                    definition,
                    arguments: ConstArguments::NONE,
                });
                // Its methods take a reference to it.
                self.table_work.brought.insert((from, ty), named);
                if !matches!(self.types[named], semantic_types::Type::Named { .. }) {
                    return named;
                }
                let methods = (methods.iter())
                    .map(|&method| self.bring_in(from, method, used_at))
                    .collect();
                self.types.define_interface(named, methods);
                named
            }
            semantic_types::Type::Function {
                parameters,
                result,
                origins,
                variadic,
            } => {
                let result = self.bring_in(from, result, used_at);
                let parameters = (parameters.iter())
                    .map(|&parameter| self.bring_in(from, parameter, used_at))
                    .collect();
                self.types.intern(semantic_types::Type::Function {
                    parameters,
                    result,
                    origins,
                    variadic,
                })
            }
            semantic_types::Type::Alias { definition, real } => {
                self.read_declaration(definition);
                let real = self.bring_in(from, real, used_at);
                self.types
                    .intern(semantic_types::Type::Alias { definition, real })
            }
            semantic_types::Type::Array {
                element, length, ..
            } => {
                let element = self.bring_in(from, element, used_at);
                let length = self.bring_in_value(from, length, used_at);
                self.types.array(element, length)
            }
            semantic_types::Type::Range { element } => {
                let element = self.bring_in(from, element, used_at);
                (self.types.range(element)).expect("a range's element is an integer in each table")
            }
            semantic_types::Type::Reference { mutable, target } => {
                let target = self.bring_in(from, target, used_at);
                self.types
                    .intern(semantic_types::Type::Reference { mutable, target })
            }
            semantic_types::Type::Slice { mutable, element } => {
                let element = self.bring_in(from, element, used_at);
                self.types
                    .intern(semantic_types::Type::Slice { mutable, element })
            }
            semantic_types::Type::InterfaceReference { mutable, interface } => {
                let interface = self.bring_in(from, interface, used_at);
                self.types
                    .intern(semantic_types::Type::InterfaceReference { mutable, interface })
            }
            // A pointer only names its target, as in its own module
            // (`resolve_pointer_type`), so a target that points back is not
            // made while it is being made; `.*` makes it (`value_type_at`).
            semantic_types::Type::RawPointer { target } => {
                let target = target.map(|target| {
                    let (semantic_types::Type::Struct {
                        definition,
                        arguments,
                        ..
                    }
                    | semantic_types::Type::Named {
                        definition,
                        arguments,
                    }) = *self.parked_types(from).written(target)
                    else {
                        return self.bring_in(from, target, used_at);
                    };
                    self.read_declaration(definition);
                    let arguments = self.bring_in_arguments(from, arguments, used_at);
                    self.types.intern(semantic_types::Type::Named {
                        definition,
                        arguments,
                    })
                });
                self.types
                    .intern(semantic_types::Type::RawPointer { target })
            }
            partless @ (semantic_types::Type::Invalid
            | semantic_types::Type::Parameter { .. }
            | semantic_types::Type::Undecided
            | semantic_types::Type::Void
            | semantic_types::Type::Bool
            | semantic_types::Type::Integer(_)
            | semantic_types::Type::Float(_)
            | semantic_types::Type::CString
            | semantic_types::Type::Str) => self.types.intern(partless),
        };
        self.table_work.brought.insert((from, ty), brought);
        brought
    }

    /// The list `arguments` of `from`'s table in the table in use
    /// (`bring_in`).
    fn bring_in_arguments(
        &mut self,
        from: ModuleId,
        arguments: ConstArguments,
        used_at: Span,
    ) -> ConstArguments {
        if arguments == ConstArguments::NONE {
            return arguments;
        }
        let given = self.parked_types(from).arguments(arguments).to_vec();
        let given: Vec<semantic_types::ConstArgument> = (given.into_iter())
            .map(|argument| match argument {
                semantic_types::ConstArgument::Type(ty) => {
                    semantic_types::ConstArgument::Type(self.bring_in(from, ty, used_at))
                }
                semantic_types::ConstArgument::Value(value) => {
                    semantic_types::ConstArgument::Value(self.bring_in_value(from, value, used_at))
                }
            })
            .collect();
        self.types.const_arguments(&given)
    }

    /// The constant `value` of `from`'s table in the table in use: its value
    /// names no type, only its type does (`bring_in`).
    fn bring_in_value(
        &mut self,
        from: ModuleId,
        value: semantic_types::CheckedConstant,
        used_at: Span,
    ) -> semantic_types::CheckedConstant {
        match value {
            semantic_types::CheckedConstant::Known(constant) => {
                semantic_types::CheckedConstant::Known(semantic_types::Constant {
                    ty: self.bring_in(from, constant.ty, used_at),
                    ..constant
                })
            }
            semantic_types::CheckedConstant::PerCopy(ty) => {
                semantic_types::CheckedConstant::PerCopy(self.bring_in(from, ty, used_at))
            }
        }
    }
}

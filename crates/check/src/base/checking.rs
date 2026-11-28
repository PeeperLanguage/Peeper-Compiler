//! The declarations being checked, innermost last
//! (`Checker::declarations_being_checked`): the module being checked, whose
//! tree alone may be read, whether a copy is being checked, and the cycle a
//! declaration closes by asking for one still being checked.

use std::sync::Arc;

use diagnostics::Diagnostic;
use model::ConstArguments;
use model::DeclarationCopy;
use model::DefId;
use model::ModuleId;
use model::entries;
use source::Span;
use tree::ast;

use crate::Checker;
use crate::Checking;

impl Checking {
    /// Whether it is `copy` of `table`, whose arguments' numbers are that
    /// table's.
    pub(crate) fn is(&self, table: ModuleId, copy: DeclarationCopy) -> bool {
        self.table == table && self.copy() == copy
    }

    /// The declaration, or copy of one, it is.
    pub(crate) fn copy(&self) -> DeclarationCopy {
        DeclarationCopy {
            definition: self.definition,
            arguments: self.arguments,
        }
    }
}

impl<'p> Checker<'p> {
    /// The frame of `definition` being checked in the table in use, given
    /// `arguments` (`Checking`), asked for at `used_at`.
    pub(crate) fn checking(
        &self,
        definition: DefId,
        arguments: ConstArguments,
        used_at: Span,
        records_facts: bool,
    ) -> Checking {
        Checking {
            definition,
            table: self.table,
            arguments,
            used_at,
            records_facts,
        }
    }

    /// What `check` finds with `checking` the innermost declaration being
    /// checked (`Checker::declarations_being_checked`).
    pub(crate) fn checking_in<T>(
        &mut self,
        checking: Checking,
        check: impl FnOnce(&mut Self) -> T,
    ) -> T {
        self.declarations_being_checked.push(checking);
        let result = check(self);
        self.declarations_being_checked.pop();
        result
    }

    /// Whether the declaration being checked is a copy (`copy_type`). A
    /// declaration's own check (`own_arguments`) is none.
    pub(crate) fn in_copy(&self) -> bool {
        let checking = self
            .declarations_being_checked
            .last()
            .expect("a declaration is being checked");
        self.internals.copies.contains_key(&checking.copy())
    }

    /// Whether the declaration being checked is a generic declaration's own
    /// check (`own_arguments`): neither a copy nor a declaration without
    /// type or `const` parameters.
    pub(crate) fn in_own_check(&self) -> bool {
        let checking =
            (self.declarations_being_checked.last()).expect("a declaration is being checked");
        checking.arguments != ConstArguments::NONE && !self.in_copy()
    }

    /// Reports the cycle that the declaration checked last closes by asking,
    /// at `closing`, for `checking[start]`: one place for each step, where a
    /// declaration names the next.
    pub(crate) fn report_cycle(&mut self, start: usize, closing: Span) {
        let modules = self.modules;
        let cycle = &self.declarations_being_checked[start..];
        let first = cycle[0].definition;
        let (first_name, first_file) = model::program::declared_name(modules, first);
        let kind = |definition| &model::program::entry(modules, definition).kind;
        let only_aliases =
            (cycle.iter()).all(|asker| matches!(kind(asker.definition), entries::EntryKind::Alias));
        let what = match kind(first) {
            entries::EntryKind::Alias if only_aliases => "is an alias of itself",
            entries::EntryKind::Constant | entries::EntryKind::Function(_) => "depends on itself",
            entries::EntryKind::Struct { .. }
            | entries::EntryKind::Interface { .. }
            | entries::EntryKind::Enum
            | entries::EntryKind::Alias => "holds itself",
        };
        let first_text = model::program::declared_path(modules, first);
        let mut diagnostic = Diagnostic::new(
            diagnostics::CIRCULAR_DEPENDENCY,
            format!("`{first_text}` {what}"),
        )
        .label(
            first_file,
            first_name.span,
            format!("`{first_text}` is defined here"),
        );
        // Each declaration of the cycle asks for the next, the last for the
        // first again.
        let asked = (cycle[1..].iter())
            .map(|asked| (asked.definition, asked.used_at))
            .chain([(first, closing)]);
        for (step, (asker, (asked, span))) in cycle.iter().zip(asked).enumerate() {
            let asker = asker.definition;
            let verb = match kind(asker) {
                entries::EntryKind::Alias => "is an alias of",
                entries::EntryKind::Constant | entries::EntryKind::Function(_) => "uses",
                entries::EntryKind::Struct { .. }
                | entries::EntryKind::Interface { .. }
                | entries::EntryKind::Enum => "holds",
            };
            let file = &modules[asker.module.index()].ast.file;
            let asker_text = model::program::declared_path(modules, asker);
            let asked_text = model::program::declared_path(modules, asked);
            let closes = if step + 1 == cycle.len() {
                ", closing the cycle"
            } else {
                ""
            };
            let message = format!("`{asker_text}` {verb} `{asked_text}`{closes}");
            diagnostic = diagnostic.label(file, span, message);
        }
        // `A + A` closes the same cycle twice: only the closing place differs.
        let labels = &diagnostic.labels;
        let same_path = |earlier: &Diagnostic| {
            earlier.code == diagnostics::CIRCULAR_DEPENDENCY
                && earlier.labels.len() == labels.len()
                && (earlier.labels.iter().zip(labels).rev().skip(1))
                    .all(|(a, b)| a.span == b.span && Arc::ptr_eq(&a.file, &b.file))
        };
        let found = &mut self.module_checks[first.module.index()].diagnostics;
        if !found.iter().any(same_path) {
            found.push(diagnostic);
        }
    }

    /// The module being checked: the innermost declaration's (`checking`).
    pub(crate) fn current_module(&self) -> ModuleId {
        let checking = self.declarations_being_checked.last();
        checking
            .expect("a declaration is being checked")
            .definition
            .module
    }

    /// The declaration `definition` as written. A module's tree is read
    /// only by work running in that module's context (`checking_in`): what
    /// others read of a declaration is its entry (`model::program::entry`).
    pub(crate) fn declaration(&self, definition: DefId) -> &'p ast::Decl {
        assert_eq!(
            definition.module,
            self.current_module(),
            "another module's declaration is read through its entry"
        );
        model::program::declaration(self.modules, definition)
    }

    /// The function `definition` as written (`declaration`).
    pub(crate) fn function_declaration(&self, definition: DefId) -> &'p ast::Function {
        match self.declaration(definition) {
            ast::Decl::Function(function) => function,
            _ => unreachable!("`{definition:?}` is a function"),
        }
    }

    /// The module being checked.
    pub(crate) fn module(&self) -> &'p model::program::Module {
        &self.modules[self.current_module().index()]
    }
}

//! The declarations being checked, innermost last (`Checker::stack`): the
//! module being checked, whose tree alone may be read, whether a copy is
//! being checked, and the cycle a declaration closes by asking for one
//! still being checked.

use diagnostics::Diagnostic;
use ids::ConstArguments;
use ids::DeclarationCopy;
use ids::DefId;
use ids::ModuleId;
use model::entries;
use source::Span;
use tree::ast;

use crate::Checker;
use crate::Finding;
use crate::Frame;

impl Frame {
    /// The declaration, or copy of one, it is.
    pub(crate) fn copy(&self) -> DeclarationCopy {
        DeclarationCopy {
            definition: self.definition,
            arguments: self.arguments,
        }
    }
}

impl<'p> Checker<'_, 'p> {
    /// A frame for checking `definition` given `arguments`, asked for at
    /// `used_at`.
    pub(crate) fn frame(
        &self,
        definition: DefId,
        arguments: ConstArguments,
        used_at: Span,
        records_facts: bool,
    ) -> Frame {
        Frame {
            definition,
            arguments,
            used_at,
            records_facts,
        }
    }

    /// What `check` finds with `frame` on top of the stack.
    pub(crate) fn in_frame<T>(&mut self, frame: Frame, check: impl FnOnce(&mut Self) -> T) -> T {
        self.tables.stack.push(frame);
        let result = check(self);
        self.tables.stack.pop();
        result
    }

    /// Whether the declaration being checked is a copy (`copy_type`). A
    /// declaration's own check (`own_arguments`) is none.
    pub(crate) fn in_copy(&self) -> bool {
        let frame = self
            .tables
            .stack
            .last()
            .expect("a declaration is being checked");
        self.tables.copies.contains_key(&frame.copy())
    }

    /// Whether the declaration being checked is a generic declaration's own
    /// check (`own_arguments`): neither a copy nor a declaration without
    /// type or `const` parameters.
    pub(crate) fn in_own_check(&self) -> bool {
        let frame = (self.tables.stack.last()).expect("a declaration is being checked");
        frame.arguments != ConstArguments::NONE && !self.in_copy()
    }

    /// Reports the cycle that the declaration checked last closes by asking,
    /// at `closing`, for `stack[start]`: one place for each step, where a
    /// declaration names the next.
    pub(crate) fn report_cycle(&mut self, start: usize, closing: Span) {
        let modules = self.modules;
        let cycle = &self.tables.stack[start..];
        let first = cycle[0].definition;
        let (first_name, _) = model::program::declared_name(modules, first);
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
            first,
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
            let asker_text = model::program::declared_path(modules, asker);
            let asked_text = model::program::declared_path(modules, asked);
            let closes = if step + 1 == cycle.len() {
                ", closing the cycle"
            } else {
                ""
            };
            let message = format!("`{asker_text}` {verb} `{asked_text}`{closes}");
            diagnostic = diagnostic.label(asker, span, message);
        }
        // `A + A` closes the same cycle twice: only the closing place differs.
        let labels = &diagnostic.labels;
        let same_path = |earlier: &Finding| {
            let earlier = &earlier.diagnostic;
            earlier.code == diagnostics::CIRCULAR_DEPENDENCY
                && earlier.labels.len() == labels.len()
                && (earlier.labels.iter().zip(labels).rev().skip(1))
                    .all(|(a, b)| a.at.span == b.at.span && a.at.owner == b.at.owner)
        };
        // A cycle is its first declaration's: the result its first frame is
        // checked in, which a copy's use labels when gathered.
        let by = (self.tables.building.iter().rev())
            .find(|&&(depth, _)| depth <= start)
            .map(|&(_, result)| result)
            .expect("a cycle is found while a result is built");
        let module = self.tables.result_module(by).index();
        let found = &mut self.tables.module_checks[module].findings;
        if !found.iter().any(same_path) {
            found.push(Finding { by, diagnostic });
        }
    }

    /// The declaration being checked: the innermost one on the stack. A place
    /// the checker finds in its text is labeled with it
    /// (`Owner::Declaration`), not with the file, so what is kept of the
    /// declaration moves with it when lines are added above it
    /// (docs/reuse-per-declaration.md, 3.1).
    pub(crate) fn current_declaration(&self) -> DefId {
        let frame = self.tables.stack.last();
        frame.expect("a declaration is being checked").definition
    }

    /// The module being checked: the innermost declaration's.
    pub(crate) fn current_module(&self) -> ModuleId {
        self.current_declaration().module
    }

    /// The declaration `definition` as written. A module's tree is read
    /// only by work running in that module's context (`in_frame`): what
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

//! The dumps `peeper -dump` writes: each module's THIR, MIR and LLVM IR as
//! text, one file per module and kind, for reading what the compiler made of
//! a program.

use std::io::Write;
use std::path::Path;

use ids::DeclarationCopy;
use model::semantic_types::Naming;
use model::semantic_types::Types;
use model::thir;

/// An IR `peeper -dump` writes, one file per module.
#[derive(Clone, Copy)]
pub enum Dump {
    Thir,
    Mir,
    Ll,
}

impl Dump {
    pub const ALL: [Dump; 3] = [Dump::Thir, Dump::Mir, Dump::Ll];

    /// The dump file's extension, which `-dump` also takes as its mode.
    pub fn extension(self) -> &'static str {
        match self {
            Dump::Thir => "thir",
            Dump::Mir => "mir",
            Dump::Ll => "ll",
        }
    }
}

/// The text of each module's dumps, gathered while the program compiles and
/// written once it has no errors. The LLVM text comes from the program's
/// `llvm::Module`s, which the driver builds once for dumps and linking.
pub struct Dumps<'p> {
    program: &'p model::program::Program,
    kinds: &'p [Dump],
    texts: Vec<Vec<String>>, // by module, then by kind; empty for `Ll`
}

impl<'p> Dumps<'p> {
    /// No text yet for any of the `kinds` of `program`'s modules.
    pub fn new(program: &'p model::program::Program, kinds: &'p [Dump]) -> Dumps<'p> {
        Dumps {
            program,
            kinds,
            texts: vec![vec![String::new(); kinds.len()]; program.modules.len()],
        }
    }

    pub fn wants_ll(&self) -> bool {
        self.kinds.iter().any(|kind| matches!(kind, Dump::Ll))
    }

    /// Adds the THIR and MIR of `function`, a function or a copy of one, to
    /// the dumps of the module that declares it.
    pub fn add(
        &mut self,
        function: DeclarationCopy,
        thir: &thir::Body,
        mir: &mir::Body,
        types: &Types,
    ) {
        let modules = &self.program.modules;
        let name = |naming| match naming {
            Naming::Declaration(definition) => model::program::declared_path(modules, definition),
            Naming::Parameter { .. } => model::program::named_text(modules, naming).to_owned(),
        };
        let copy_name = |copy| model::program::copy_name(modules, types, copy);
        let module = function.definition.module.index();
        let file = &modules[module].ast.file;
        let texts = &mut self.texts[module];
        for (text, kind) in texts.iter_mut().zip(self.kinds) {
            let body = match kind {
                Dump::Thir => thir.text(types, file, name),
                Dump::Mir => mir.text(file, copy_name),
                Dump::Ll => continue,
            };
            text.push_str("fn ");
            text.push_str(&copy_name(function));
            text.push_str(":\n");
            text.push_str(&body);
        }
    }

    /// Writes each module's dumps under `folder`, at its import path with `:`
    /// as a folder (`myapp:deep/x` to `myapp/deep/x.mir`), and names each file
    /// written in `out`; `ll` holds each module's LLVM text when asked for. A
    /// module with no functions gets no file.
    pub fn write(
        &self,
        folder: &Path,
        ll: &[llvm::Module],
        out: &mut impl Write,
    ) -> std::io::Result<()> {
        for (index, (module, texts)) in self.program.modules.iter().zip(&self.texts).enumerate() {
            for (kind, text) in self.kinds.iter().zip(texts) {
                let text = match kind {
                    Dump::Ll if ll[index].is_empty() => continue,
                    Dump::Ll => &ll[index].text(),
                    _ if text.is_empty() => continue,
                    _ => text,
                };
                let file = folder.join(format!(
                    "{}.{}",
                    module.path.replace(':', "/"),
                    kind.extension()
                ));
                std::fs::create_dir_all(file.parent().unwrap_or(folder))?;
                std::fs::write(&file, text)?;
                writeln!(out, "wrote {}", file.display())?;
            }
        }
        Ok(())
    }
}

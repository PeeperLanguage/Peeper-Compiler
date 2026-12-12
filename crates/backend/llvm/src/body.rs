//! One function's `define`, written from its MIR of core concepts
//! (the `mir` crate): each MIR block a jump reaches is an LLVM block
//! (`bb3`), and a `Check` branches to a panic block and goes on in a new
//! one (`bb3.1`).
//! Every slot is bytes on the stack, so no language type is read here: the
//! MIR's classes, sizes and passings are all the writer knows.

use std::fmt;
use std::fmt::Display;
use std::fmt::Write;
use std::sync::Arc;

use arena::Id;
use ids::ConstArguments;
use ids::DeclarationCopy;
use runtime_abi::abi;
use runtime_abi::messages;
use runtime_abi::symbols;
use rustc_hash::FxHashMap;
use source::SourceMap;
use source::Span;

use crate::Module;
use crate::debug_info;
use crate::text;

/// The intrinsic that copies bytes from one place to another.
const MEMCPY: &str = "llvm.memcpy.p0.p0.i64";
/// C's, which LLVM writes as loads for a small known size.
const MEMCMP: &str = "memcmp";

/// A function the compile checked, for a worker to write.
pub(crate) struct Defined {
    pub(crate) copy: DeclarationCopy,
    /// As a debugger shows it, `const` arguments too; empty in a release
    /// build.
    pub(crate) shown_name: String,
    /// Where its name is declared, for its line in a debugger; empty in a
    /// release build.
    pub(crate) declared_at: Span,
    /// Shared with the compile, which keeps it for runs at compile time.
    pub(crate) body: Arc<mir::Body>,
}

impl Module<'_> {
    /// Adds the function `defined`, whose text `map` finds: one of this module,
    /// or a copy this module calls, which each module that calls it writes
    /// and the linker keeps once.
    /// `symbols` holds the symbol of it and of each function it names;
    /// `debug_types` what its slots' debug types are, in a debug build.
    pub(crate) fn add_body(
        &mut self,
        defined: &Defined,
        map: &SourceMap,
        symbols: &FxHashMap<DeclarationCopy, String>,
        debug_types: &mir::DebugTypes,
    ) {
        let Defined {
            copy,
            shown_name,
            declared_at,
            body,
        } = defined;
        let symbol = &symbols[copy];
        let globals = (body.globals.iter())
            .map(|global| match global {
                mir::Global::Bytes(bytes) => self.add_string(bytes),
                mir::Global::Functions(entries) => self.add_table(entries, symbols),
            })
            .collect();
        let (subprogram, scopes) = self
            .add_debug_info(*declared_at, map, symbol, shown_name, body, debug_types)
            .unzip();
        let targets = jump_targets(body);
        let mut writer = Writer {
            module: self,
            body,
            map,
            symbols,
            globals,
            scopes: scopes.unwrap_or_default(),
            locations: FxHashMap::default(),
            panics: String::new(),
            memory: String::new(),
            block: 0,
            checked: 0,
            targets,
            read: values_read(body),
        };
        // Written straight onto the module's functions, taken out while
        // `writer` borrows the module.
        let mut out = std::mem::take(&mut writer.module.functions);
        let (result, parameters) = peeper_types(&body.signature);
        // A result kept in memory is written where the hidden first
        // parameter points.
        let hidden = body.signature.hidden_parameters() as usize;
        let parameters = (parameters.iter().enumerate()).map(|(index, ty)| {
            fmt::from_fn(move |out| match index.checked_sub(hidden) {
                Some(written) => write!(out, "{ty} %a{written}"),
                None => write!(out, "{ty} %result"),
            })
        });
        let is_copy = copy.arguments != ConstArguments::NONE;
        // COFF needs a COMDAT so the linker can keep one copy.
        let comdat = is_copy && writer.module.target.os == machine::Os::Windows;
        if comdat {
            _ = writeln!(out, "${} = comdat any", text::quoted(symbol.as_bytes()));
        }
        _ = write!(
            out,
            "define {}{result} {}({}){}",
            if is_copy { "linkonce_odr " } else { "" },
            text::global(symbol),
            text::comma_separated(parameters),
            if comdat { " comdat" } else { "" },
        );
        if let Some(subprogram) = subprogram {
            _ = write!(out, " !dbg !{subprogram}");
        }
        out.push_str(" {\nentry:\n");
        writer.write_slots(&mut out, debug_types);
        let entry_end = out.len();
        _ = writeln!(out, "  br label %bb{}", writer.targets[0].index());
        // Not written: code after a `return` or a `break`, kept in the MIR for
        // the unreachable code warning, and blocks jumped past (`jump_targets`).
        let reached = body.reachable();
        for block in body.blocks.ids() {
            if reached[block.index()] && writer.targets[block.index()] == block {
                writer.write_block(&mut out, block);
            }
        }
        let Writer { panics, memory, .. } = writer;
        // Most functions call no C function that takes memory; inserting
        // nothing would still move the whole function.
        if !memory.is_empty() {
            out.insert_str(entry_end, &memory);
        }
        out.push_str(&panics);
        out.push_str("}\n\n");
        self.functions = out;
        self.written.functions.insert(symbol.clone());
    }

    /// Notes the `declare` of `symbol`, a function taking and giving values
    /// as `signature` says, in Peeper's convention, and gives its LLVM name.
    fn declare_function(&mut self, symbol: &str, signature: &mir::Signature) -> String {
        let callee = text::global(symbol);
        self.declare(symbol, || {
            let (result, parameters) = peeper_types(signature);
            let parameters = text::comma_separated(parameters.iter());
            format!("declare {result} {callee}({parameters})\n\n")
        });
        callee
    }

    /// The global holding the table of functions `entries`, written once
    /// per module, with a `declare` of each.
    fn add_table(
        &mut self,
        entries: &[(DeclarationCopy, mir::Signature)],
        symbols: &FxHashMap<DeclarationCopy, String>,
    ) -> String {
        let mut constant = format!("[{} x ptr] [", entries.len());
        for (index, (copy, signature)) in entries.iter().enumerate() {
            let callee = self.declare_function(&symbols[copy], signature);
            let separator = if index > 0 { ", " } else { "" };
            _ = write!(constant, "{separator}ptr {callee}");
        }
        constant.push(']');
        let count = self.written.tables.len();
        let id = *self
            .written
            .tables
            .entry(constant)
            .or_insert_with_key(|constant| {
                _ = writeln!(
                    self.strings,
                    "@.table.{count} = private unnamed_addr constant {constant}"
                );
                count
            });
        format!("@.table.{id}")
    }
}

/// The LLVM type of a register of `class`.
fn llvm_type(class: mir::Class) -> impl Display {
    fmt::from_fn(move |out| match class {
        mir::Class::F32 => out.write_str("float"),
        mir::Class::F64 => out.write_str("double"),
        // `i32`, `i200`, `ptr`, as the MIR's dump names them.
        _ => class.fmt(out),
    })
}

/// The instruction an `Integer` of `operation` is; a signed division by
/// what may be -1 is `signed_division`'s lines.
pub fn integer_instruction(operation: mir::IntegerOp) -> &'static str {
    match operation {
        mir::IntegerOp::Add => "add",
        mir::IntegerOp::Subtract => "sub",
        mir::IntegerOp::Multiply => "mul",
        mir::IntegerOp::SignedDivide => "sdiv",
        mir::IntegerOp::UnsignedDivide => "udiv",
        mir::IntegerOp::SignedRemainder => "srem",
        mir::IntegerOp::UnsignedRemainder => "urem",
        mir::IntegerOp::ShiftLeft => "shl",
        mir::IntegerOp::SignedShiftRight => "ashr",
        mir::IntegerOp::UnsignedShiftRight => "lshr",
        mir::IntegerOp::And => "and",
        mir::IntegerOp::Or => "or",
        mir::IntegerOp::Xor => "xor",
    }
}

/// The instruction a `Float` of `operation` is.
pub fn float_instruction(operation: mir::FloatOp) -> &'static str {
    match operation {
        mir::FloatOp::Add => "fadd",
        mir::FloatOp::Subtract => "fsub",
        mir::FloatOp::Multiply => "fmul",
        mir::FloatOp::Divide => "fdiv",
        mir::FloatOp::Remainder => "frem",
    }
}

/// The `icmp` or `fcmp` with its condition that compares two registers of
/// `class` as `comparison`.
pub fn comparison_instruction(comparison: mir::Comparison, class: mir::Class) -> &'static str {
    let float = matches!(class, mir::Class::F32 | mir::Class::F64);
    match comparison {
        mir::Comparison::Equal if float => "fcmp oeq",
        mir::Comparison::NotEqual if float => "fcmp une",
        mir::Comparison::Equal => "icmp eq",
        mir::Comparison::NotEqual => "icmp ne",
        mir::Comparison::SignedLess => "icmp slt",
        mir::Comparison::SignedLessOrEqual => "icmp sle",
        mir::Comparison::UnsignedLess => "icmp ult",
        mir::Comparison::UnsignedLessOrEqual => "icmp ule",
        mir::Comparison::FloatLess => "fcmp olt",
        mir::Comparison::FloatLessOrEqual => "fcmp ole",
    }
}

/// The cast instruction of `cast`; a float to an integer is the
/// saturating intrinsic `saturating_cast` names instead.
pub fn cast_instruction(cast: mir::Cast) -> &'static str {
    match cast {
        mir::Cast::SignExtend => "sext",
        mir::Cast::ZeroExtend => "zext",
        mir::Cast::Truncate => "trunc",
        mir::Cast::SignedToFloat => "sitofp",
        mir::Cast::UnsignedToFloat => "uitofp",
        mir::Cast::FloatWiden => "fpext",
        mir::Cast::FloatNarrow => "fptrunc",
        mir::Cast::PointerCast => "bitcast",
        mir::Cast::FloatToSigned { .. } | mir::Cast::FloatToUnsigned { .. } => {
            unreachable!("a float becomes an integer by `saturating_cast`")
        }
    }
}

/// The intrinsic that converts a float of `from` to an integer of `bits`
/// bits, toward zero and to the nearest end of its range, for a
/// `FloatTo*` conversion, and whether it is signed.
pub fn saturating_cast(cast: mir::Cast, from: mir::Class) -> (String, bool) {
    let (bits, signed) = match cast {
        mir::Cast::FloatToSigned { bits } => (bits, true),
        mir::Cast::FloatToUnsigned { bits } => (bits, false),
        _ => unreachable!("only a float to an integer saturates"),
    };
    let kind = if signed { "fptosi" } else { "fptoui" };
    let float = if from == mir::Class::F32 {
        "f32"
    } else {
        "f64"
    };
    (format!("llvm.{kind}.sat.i{bits}.{float}"), signed)
}

/// The lines that give `left / right` or `left % right`, both of the LLVM
/// type `ty`, signed, as `name`, each ended by `location`. The lowest value
/// divided by -1 wraps to itself, which LLVM leaves undefined: it divides
/// by 1 instead and negates, so the remainder is 0 as it should be.
pub fn signed_division(
    name: &str,
    operation: mir::IntegerOp,
    ty: &dyn Display,
    left: &dyn Display,
    right: &dyn Display,
    location: &dyn Display,
) -> String {
    let mut out = format!(
        "  {name}.m = icmp eq {ty} {right}, -1{location}\n  \
         {name}.d = select i1 {name}.m, {ty} 1, {ty} {right}{location}\n"
    );
    if operation == mir::IntegerOp::SignedRemainder {
        _ = writeln!(out, "  {name} = srem {ty} {left}, {name}.d{location}");
        return out;
    }
    _ = writeln!(
        out,
        "  {name}.q = sdiv {ty} {left}, {name}.d{location}\n  \
         {name}.n = sub {ty} 0, {left}{location}\n  \
         {name} = select i1 {name}.m, {ty} {name}.n, {ty} {name}.q{location}"
    );
    out
}

/// `bits` as an LLVM constant of `class` (docs/ir-design.md, "Integer
/// values must match LLVM"): an integer in decimal, read as signed, a float
/// as the hexadecimal of its value as an `f64`, as LLVM reads a `float`
/// too, and the pointer 0 as `null`.
pub fn constant_text(class: mir::Class, bits: [u64; 2]) -> impl Display {
    fmt::from_fn(move |out| match class {
        mir::Class::I128 => write!(out, "{}", mir::constant_value(bits) as i128),
        mir::Class::I8 | mir::Class::I16 | mir::Class::I32 | mir::Class::I64 => {
            let unused = 64 - class.bits();
            write!(out, "{}", ((bits[0] << unused) as i64) >> unused)
        }
        mir::Class::F32 => write!(out, "0x{:016X}", widened(bits[0] as u32)),
        mir::Class::F64 => write!(out, "0x{:016X}", bits[0]),
        mir::Class::Pointer => {
            assert_eq!(bits[0], 0, "a pointer constant is null");
            out.write_str("null")
        }
        mir::Class::Wide(_) => unreachable!("a wide constant is read-only data"),
    })
}

/// The bits of the `f32` of bits `bits` as an `f64`: the same value, and a
/// NaN with the same payload, which a conversion may quiet.
fn widened(bits: u32) -> u64 {
    let value = f32::from_bits(bits);
    if !value.is_nan() {
        return f64::from(value).to_bits();
    }
    let sign = u64::from(bits >> 31) << 63;
    sign | 0x7FF << 52 | u64::from(bits & 0x7F_FFFF) << 29
}

/// The LLVM types a function of `signature` gives and takes, in Peeper's
/// convention: a value in memory by its address, a result in memory where
/// a hidden first parameter points.
fn peeper_types(signature: &mir::Signature) -> (String, Vec<String>) {
    let mut parameters = Vec::with_capacity(signature.parameters.len() + 1);
    let result = match signature.result {
        Some(mir::Passing::Register { class, .. }) => llvm_type(class).to_string(),
        Some(mir::Passing::Memory { .. }) => {
            parameters.push("ptr".to_string());
            "void".to_string()
        }
        None => "void".to_string(),
    };
    parameters.extend(
        (signature.parameters.iter())
            .map(|passing| llvm_type(passing.register_class()).to_string()),
    );
    (result, parameters)
}

/// The LLVM type of a register of `class` C widens as `extension` says,
/// with the attribute that tells so: after the type for a parameter
/// (`i8 zeroext`), before it for a `result` (`zeroext i8`).
fn c_register_type(class: mir::Class, extension: Option<mir::Extension>, result: bool) -> String {
    let attribute = match extension {
        Some(mir::Extension::Sign) => "signext",
        Some(mir::Extension::Zero) => "zeroext",
        None => return llvm_type(class).to_string(),
    };
    let ty = llvm_type(class);
    if result {
        format!("{attribute} {ty}")
    } else {
        format!("{ty} {attribute}")
    }
}

/// Writing one function's `define`, into the `out` its methods are given.
struct Writer<'m, 'p, 'b> {
    module: &'m mut Module<'p>,
    body: &'b mir::Body,
    map: &'b SourceMap, // finds the text the body's spans are in
    symbols: &'b FxHashMap<DeclarationCopy, String>,
    globals: Vec<String>,                      // each global's address
    scopes: Vec<usize>, // by debug scope, its metadata; none in a release build
    locations: FxHashMap<(usize, u32), usize>, // each scope and offset's DILocation
    panics: String,     // the blocks that call the panic function, after the others
    /// The `alloca` of the memory a C call passes a value in, for the entry
    /// block, so a loop reuses it.
    memory: String,
    block: usize,                 // the MIR block being written
    checked: usize,               // its checks so far, each of which starts a block
    targets: Vec<Id<mir::Block>>, // where a jump to each block goes (`jump_targets`)
    /// By instruction, whether its value is read as a byte, not only as a
    /// truth; a comparison is widened to a byte only then.
    read: Vec<bool>,
}

impl Writer<'_, '_, '_> {
    /// The `alloca` of each slot and, in a debug build, the debug
    /// declaration of each one a debugger shows.
    fn write_slots(&mut self, out: &mut String, debug_types: &mir::DebugTypes) {
        let body = self.body;
        for slot in body.slots.ids() {
            let index = slot.index();
            let data = &body.slots[slot];
            if body.parameter_in_memory(slot).is_none() {
                _ = writeln!(
                    out,
                    "  %s{index} = alloca [{} x i8], align {}",
                    data.size, data.align
                );
            }
            let (Some(debug_type), Some(name), Some(metadata)) =
                (data.debug_type, &data.name, &mut self.module.metadata)
            else {
                continue;
            };
            let pointer_bits = self.module.target.pointer_bits;
            let debug_type = metadata.debug_type(debug_types, debug_type, pointer_bits);
            let (file, declared) = self
                .map
                .locate_in_declaration(body.declaration, body.slots.span(slot));
            let file_metadata = metadata.file_node(&file.path);
            let (line, _) = file.position(declared.start as usize);
            let argument = if index < body.signature.parameters.len() {
                format!("arg: {}, ", index + 1)
            } else {
                String::new()
            };
            let declared = metadata.add(format_args!(
                "!DILocalVariable(name: {}, {argument}scope: !{}, file: !{file_metadata}, line: {line}, type: !{debug_type})",
                text::quoted(name.as_bytes()),
                self.scopes[data.debug_scope.index()],
            ));
            let location = self.location(body.slots.span(slot), data.debug_scope);
            _ = writeln!(
                out,
                "  call void @llvm.dbg.declare(metadata ptr {}, \
                 metadata !{declared}, metadata !DIExpression()){location}",
                slot_name(body, slot),
            );
        }
    }

    /// The DILocation of where `span` starts, in the debug scope
    /// `debug_scope`, as the end of a line; nothing in a release build.
    fn location(
        &mut self,
        span: Span,
        debug_scope: Id<mir::DebugScope>,
    ) -> debug_info::DebugLocation {
        let Some(metadata) = &mut self.module.metadata else {
            return debug_info::DebugLocation(None);
        };
        let scope = self.scopes[debug_scope.index()];
        let (map, body) = (self.map, self.body);
        // An offset has one line and column, so it is the key: they are
        // found only for a new node.
        let id = *self
            .locations
            .entry((scope, span.start))
            .or_insert_with(|| {
                let (file, span) = map.locate_in_declaration(body.declaration, span);
                let (line, column) = debug_info::debug_position(file, span.start as usize);
                metadata.add(format_args!(
                    "!DILocation(line: {line}, column: {column}, scope: !{scope})"
                ))
            });
        debug_info::DebugLocation(Some(id))
    }

    fn operand(&self, operand: mir::Operand) -> impl Display {
        fmt::from_fn(move |out| self.write_operand(out, operand))
    }

    /// Writes `operand`. The address of a place no step moves from is its
    /// root's, which no instruction computes (`write_place`).
    fn write_operand(&self, out: &mut fmt::Formatter, operand: mir::Operand) -> fmt::Result {
        match operand {
            mir::Operand::Value(id) => match &self.body.instructions[id].kind {
                mir::InstructionKind::Address { place, .. }
                | mir::InstructionKind::Borrow { place, .. }
                    if place.steps.iter().all(|&step| folded(step).is_none()) =>
                {
                    self.root(place.root).fmt(out)
                }
                _ => write!(out, "%i{}", id.index()),
            },
            mir::Operand::Constant { class, bits } => constant_text(class, bits).fmt(out),
            mir::Operand::Parameter(index) => write!(out, "%a{index}"),
            mir::Operand::Global(index) => out.write_str(&self.globals[index as usize]),
        }
    }

    /// The address `root` names.
    fn root(&self, root: mir::Root) -> impl Display {
        fmt::from_fn(move |out| match root {
            mir::Root::Slot(slot) => out.write_str(&slot_name(self.body, slot)),
            mir::Root::At(at) => self.write_operand(out, at),
            mir::Root::Result => out.write_str("%result"),
        })
    }

    /// `operand` with its type before it, as an argument.
    fn typed(&self, operand: mir::Operand) -> impl Display {
        let class = self
            .body
            .class_of(operand)
            .expect("an operand is a register");
        let ty = llvm_type(class);
        fmt::from_fn(move |out| write!(out, "{ty} {}", self.operand(operand)))
    }

    /// The `i1` that is true when the `I8` `condition` is not 0: a
    /// comparison's own, else one written as `name`.
    fn write_truth(
        &self,
        out: &mut String,
        condition: mir::Operand,
        name: &str,
        location: &debug_info::DebugLocation,
    ) -> String {
        if let mir::Operand::Value(id) = condition
            && let mir::InstructionKind::Compare { .. } = self.body.instructions[id].kind
        {
            return format!("%i{}.c", id.index());
        }
        _ = writeln!(
            out,
            "  {name} = icmp ne i8 {}, 0{location}",
            self.operand(condition)
        );
        name.to_string()
    }

    /// Writes the instructions that find `place`'s address and gives it:
    /// its root's when no step moves from there, else `name`, with the
    /// steps before the last named from it (`name.1`).
    fn write_place(
        &mut self,
        out: &mut String,
        place: &mir::Place,
        name: &str,
        location: &debug_info::DebugLocation,
    ) -> String {
        let mut at = self.root(place.root).to_string();
        // Offsets in a row, with constant indexes, add up to one.
        let mut steps: Vec<mir::Step> = Vec::with_capacity(place.steps.len());
        for step in place.steps.iter().filter_map(|&step| folded(step)) {
            match (step, steps.last_mut()) {
                (mir::Step::Offset(bytes), Some(mir::Step::Offset(sum))) => *sum += bytes,
                _ => steps.push(step),
            }
        }
        for (position, &step) in steps.iter().enumerate() {
            let to = if position + 1 == steps.len() {
                name.to_string()
            } else {
                format!("{name}.{}", position + 1)
            };
            match step {
                mir::Step::Offset(bytes) => {
                    _ = writeln!(
                        out,
                        "  {to} = getelementptr inbounds i8, ptr {at}, i64 {bytes}{location}"
                    );
                }
                mir::Step::Through { .. } => {
                    _ = writeln!(out, "  {to} = load ptr, ptr {at}{location}");
                }
                // Lowering checked the index is inside.
                mir::Step::Index { index, size, .. } => {
                    _ = writeln!(
                        out,
                        "  {to} = getelementptr inbounds [{size} x i8], ptr {at}, {}{location}",
                        self.typed(index)
                    );
                }
            }
            at = to;
        }
        at
    }

    fn write_block(&mut self, out: &mut String, block: Id<mir::Block>) {
        _ = writeln!(out, "bb{}:", block.index());
        let body = self.body;
        let data = &body.blocks[block];
        (self.block, self.checked) = (block.index(), 0);
        for id in body.lists.items(data.instructions) {
            self.write_instruction(out, id);
        }
        // The line, then the location of its span, if it has one.
        let span = match &data.terminator {
            &mir::Terminator::Jump(target) => {
                let target = self.targets[target.index()];
                _ = write!(out, "  br label %bb{}", target.index());
                None
            }
            &mir::Terminator::Branch {
                condition,
                span,
                then,
                otherwise,
            } => {
                let location = self.location(span, data.debug_scope);
                let name = format!("%bb{}.c", block.index());
                let condition = self.write_truth(out, condition, &name, &location);
                _ = write!(
                    out,
                    "  br i1 {condition}, label %bb{}, label %bb{}",
                    self.targets[then.index()].index(),
                    self.targets[otherwise.index()].index()
                );
                Some(span)
            }
            &mir::Terminator::Return {
                value: Some(value),
                span,
            } => {
                _ = write!(out, "  ret {}", self.typed(value));
                Some(span)
            }
            mir::Terminator::Panic { message, span } => {
                self.write_panic(out, message, *span, data.debug_scope);
                None
            }
            // The missing-return check gives such a function an error, and
            // a function with an error is not written.
            &mir::Terminator::FallOff(_) if body.signature.result.is_some() => {
                unreachable!("a function with a result falls off its end")
            }
            &mir::Terminator::Return { value: None, span } | &mir::Terminator::FallOff(span) => {
                out.push_str("  ret void");
                Some(span)
            }
        };
        let location = span.map_or(debug_info::DebugLocation(None), |span| {
            self.location(span, data.debug_scope)
        });
        _ = writeln!(out, "{location}");
    }

    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    fn write_instruction(&mut self, out: &mut String, id: Id<mir::Instruction>) {
        let body = self.body;
        let mir::Instruction { kind, debug_scope } = &body.instructions[id];
        if !kind.runs() {
            return; // for the path checks only
        }
        let location = self.location(body.instructions.span(id), *debug_scope);
        let name = format!("%i{}", id.index());
        match kind {
            mir::InstructionKind::Integer {
                operation: mir::IntegerOp::Add,
                class: mir::Class::Pointer,
                left,
                right,
            } => {
                // An address may point anywhere, so not `inbounds`.
                _ = writeln!(
                    out,
                    "  {name} = getelementptr i8, ptr {}, {}{location}",
                    self.operand(*left),
                    self.typed(*right)
                );
            }
            &mir::InstructionKind::Integer {
                operation:
                    operation @ (mir::IntegerOp::SignedDivide | mir::IntegerOp::SignedRemainder),
                class,
                left,
                right,
            } if !self.divides_by_other_than_minus_one(right, class) => {
                let (left, right) = (self.operand(left), self.operand(right));
                out.push_str(&signed_division(
                    &name,
                    operation,
                    &llvm_type(class),
                    &left,
                    &right,
                    &location,
                ));
            }
            mir::InstructionKind::Integer {
                operation,
                class,
                left,
                right,
            } => {
                _ = writeln!(
                    out,
                    "  {name} = {} {} {}, {}{location}",
                    integer_instruction(*operation),
                    llvm_type(*class),
                    self.operand(*left),
                    self.operand(*right)
                );
            }
            mir::InstructionKind::Float {
                operation,
                class,
                left,
                right,
            } => {
                _ = writeln!(
                    out,
                    "  {name} = {} {} {}, {}{location}",
                    float_instruction(*operation),
                    llvm_type(*class),
                    self.operand(*left),
                    self.operand(*right)
                );
            }
            mir::InstructionKind::Compare {
                comparison,
                class,
                left,
                right,
            } => {
                _ = writeln!(
                    out,
                    "  {name}.c = {} {} {}, {}{location}",
                    comparison_instruction(*comparison, *class),
                    llvm_type(*class),
                    self.operand(*left),
                    self.operand(*right)
                );
                if self.read[id.index()] {
                    _ = writeln!(out, "  {name} = zext i1 {name}.c to i8{location}");
                }
            }
            &mir::InstructionKind::Convert {
                cast:
                    cast @ (mir::Cast::FloatToSigned { bits } | mir::Cast::FloatToUnsigned { bits }),
                from,
                to,
                value,
            } => {
                let (intrinsic, signed) = saturating_cast(cast, from);
                let (from_text, saturated) = (llvm_type(from), format!("i{bits}"));
                self.module.declare(&intrinsic, || {
                    format!("declare {saturated} @{intrinsic}({from_text})\n\n")
                });
                let called = if bits == to.bits() {
                    name.clone()
                } else {
                    format!("{name}.s")
                };
                _ = writeln!(
                    out,
                    "  {called} = call {saturated} @{intrinsic}({}){location}",
                    self.typed(value)
                );
                if called != name {
                    let extension = if signed { "sext" } else { "zext" };
                    _ = writeln!(
                        out,
                        "  {name} = {extension} {saturated} {called} to {}{location}",
                        llvm_type(to)
                    );
                }
            }
            mir::InstructionKind::Convert {
                cast,
                from,
                to,
                value,
            } => {
                _ = writeln!(
                    out,
                    "  {name} = {} {} {} to {}{location}",
                    cast_instruction(*cast),
                    llvm_type(*from),
                    self.operand(*value),
                    llvm_type(*to)
                );
            }
            mir::InstructionKind::Load { class, place } => {
                let address = self.write_place(out, place, &format!("{name}.a"), &location);
                // Read-only data is bytes, aligned to none.
                let align = if let mir::Root::At(mir::Operand::Global(_)) = place.root {
                    ", align 1"
                } else {
                    ""
                };
                _ = writeln!(
                    out,
                    "  {name} = load {}, ptr {address}{align}{location}",
                    llvm_type(*class)
                );
            }
            mir::InstructionKind::Store {
                class,
                place,
                value,
                ..
            } => {
                let address = self.write_place(out, place, &name, &location);
                _ = writeln!(
                    out,
                    "  store {} {}, ptr {address}{location}",
                    llvm_type(*class),
                    self.operand(*value)
                );
            }
            mir::InstructionKind::Copy { to, from, size, .. } => {
                let to = self.write_place(out, to, &format!("{name}.t"), &location);
                let from = self.write_place(out, from, &format!("{name}.f"), &location);
                self.module.declare(MEMCPY, || {
                    format!("declare void @{MEMCPY}(ptr, ptr, i64, i1)\n\n")
                });
                _ = writeln!(
                    out,
                    "  call void @{MEMCPY}(ptr {to}, ptr {from}, i64 {size}, i1 false){location}"
                );
            }
            mir::InstructionKind::CompareBytes { left, right, size } => {
                let left = self.write_place(out, left, &format!("{name}.l"), &location);
                let right = self.write_place(out, right, &format!("{name}.r"), &location);
                let class = (self.body.class_of(*size)).expect("a size is a register");
                let size_type = llvm_type(class);
                self.module.declare(MEMCMP, || {
                    format!("declare i32 @{MEMCMP}(ptr, ptr, {size_type})\n\n")
                });
                _ = writeln!(
                    out,
                    "  {name}.m = call i32 @{MEMCMP}(ptr {left}, ptr {right}, {}){location}",
                    self.typed(*size)
                );
                _ = writeln!(out, "  {name}.c = icmp eq i32 {name}.m, 0{location}");
                _ = writeln!(out, "  {name} = zext i1 {name}.c to i8{location}");
            }
            // With no step, the address is the root's (`write_operand`).
            mir::InstructionKind::Address { place, .. }
            | mir::InstructionKind::Borrow { place, .. } => {
                self.write_place(out, place, &name, &location);
            }
            mir::InstructionKind::Call {
                callee,
                signature,
                arguments,
                result,
            } => {
                let signature = &body.signatures[*signature as usize];
                // The checker gives a C function no result in memory.
                if let Some(c) = &signature.c {
                    self.write_c_call(out, &name, signature, c, arguments, &location);
                } else {
                    // A result kept in memory is written where the hidden
                    // first argument points.
                    let result_at = (result.as_ref()).map(|(place, _)| {
                        self.write_place(out, place, &format!("{name}.a"), &location)
                    });
                    let (callee, at) = (*callee, result_at.as_deref());
                    self.write_call(out, &name, callee, signature, at, arguments, &location);
                }
            }
            mir::InstructionKind::Check { failed, message } => {
                self.checked += 1;
                let next = format!("bb{}.{}", self.block, self.checked);
                let panic = format!("{next}.panic");
                let failed = self.write_truth(out, *failed, &format!("{name}.c"), &location);
                _ = writeln!(
                    out,
                    "  br i1 {failed}, label %{panic}, label %{next}{location}\n{next}:"
                );
                let mut panics = std::mem::take(&mut self.panics);
                _ = writeln!(panics, "{panic}:");
                let span = body.instructions.span(id);
                self.write_panic(&mut panics, message.as_bytes(), span, *debug_scope);
                panics.push('\n');
                self.panics = panics;
            }
            mir::InstructionKind::Moved { .. }
            | mir::InstructionKind::Dead(_)
            | mir::InstructionKind::Hold(_) => {
                unreachable!("returned above")
            }
        }
    }

    /// Whether `divisor`, of `class`, is a constant other than -1, by which
    /// a signed division cannot overflow.
    fn divides_by_other_than_minus_one(&self, divisor: mir::Operand, class: mir::Class) -> bool {
        let mir::Operand::Constant { bits, .. } = divisor else {
            return false;
        };
        let all = u128::MAX >> (128 - class.bits());
        mir::constant_value(bits) != all
    }

    /// Writes the call, as `name`, of `callee` in Peeper's convention, with
    /// `arguments` after `result_at`, the address a result kept in memory
    /// is written to, after noting its declaration.
    #[allow(clippy::too_many_arguments)] // each is part of the one call
    fn write_call(
        &mut self,
        out: &mut String,
        name: &str,
        callee: mir::Callee,
        signature: &mir::Signature,
        result_at: Option<&str>,
        arguments: &[mir::Operand],
        location: &debug_info::DebugLocation,
    ) {
        let callee = match callee {
            mir::Callee::Function(function) => self
                .module
                .declare_function(&self.symbols[&function], signature),
            mir::Callee::Pointer(address) => self.operand(address).to_string(),
        };
        let (result, _) = peeper_types(signature);
        let separator = if arguments.is_empty() { "" } else { ", " };
        let result_at = fmt::from_fn(|out| match result_at {
            Some(address) => write!(out, "ptr {address}{separator}"),
            None => Ok(()),
        });
        let arguments =
            text::comma_separated(arguments.iter().map(|&argument| self.typed(argument)));
        out.push_str("  ");
        if let Some(mir::Passing::Register { .. }) = signature.result {
            _ = write!(out, "{name} = ");
        }
        _ = writeln!(
            out,
            "call {result} {callee}({result_at}{arguments}){location}"
        );
    }

    /// Writes the call, as `name`, of the C function `c` names with
    /// `arguments`, each passed as `c` says, after noting its declaration.
    /// A value C takes or gives in memory or in pieces is the register's,
    /// resized to that memory as `signature` says it is signed.
    fn write_c_call(
        &mut self,
        out: &mut String,
        name: &str,
        signature: &mir::Signature,
        c: &mir::CSignature,
        arguments: &[mir::Operand],
        location: &debug_info::DebugLocation,
    ) {
        // The memory a result C gives there or in pieces is read from.
        let returned = format!("{name}.r");
        let (mut declared, mut passed) = (Vec::new(), Vec::new());
        if let Some(mir::CPassing::Memory { size, align, .. }) = c.result {
            _ = writeln!(
                self.memory,
                "  {returned} = alloca [{size} x i8], align {align}"
            );
            let parameter = format!("ptr sret([{size} x i8]) align {align}");
            passed.push(format!("{parameter} {returned}"));
            declared.push(parameter);
        }
        let parameters = arguments
            .iter()
            .zip(&c.parameters)
            .zip(&signature.parameters);
        for (index, ((&argument, &passing), &peeper)) in parameters.enumerate() {
            let mir::Passing::Register { class, signed } = peeper else {
                unreachable!("only a scalar passes to C")
            };
            let (path, value) = (
                format!("{name}.{index}"),
                self.operand(argument).to_string(),
            );
            match passing {
                mir::CPassing::Register { extension } => {
                    let parameter = c_register_type(class, extension, false);
                    passed.push(format!("{parameter} {value}"));
                    declared.push(parameter);
                }
                mir::CPassing::Pieces { count, bits } => {
                    let width = count * bits;
                    let whole = format!("{path}.x");
                    let whole =
                        write_resized(out, &whole, &value, class.bits(), width, signed, location);
                    for piece in 0..count {
                        let shift = piece * bits;
                        _ = writeln!(
                            out,
                            "  {path}.s{piece} = lshr i{width} {whole}, {shift}{location}\n  \
                             {path}.p{piece} = trunc i{width} {path}.s{piece} to i{bits}{location}"
                        );
                        passed.push(format!("i{bits} {path}.p{piece}"));
                        declared.push(format!("i{bits}"));
                    }
                }
                // A copy C may change.
                mir::CPassing::Memory {
                    size,
                    align,
                    by_value,
                } => {
                    _ = writeln!(
                        self.memory,
                        "  {path} = alloca [{size} x i8], align {align}"
                    );
                    let width = (size * 8) as u32;
                    let whole = format!("{path}.x");
                    let whole =
                        write_resized(out, &whole, &value, class.bits(), width, signed, location);
                    _ = writeln!(
                        out,
                        "  store i{width} {whole}, ptr {path}, align {align}{location}"
                    );
                    let parameter = if by_value {
                        format!("ptr byval([{size} x i8]) align {align}")
                    } else {
                        "ptr".to_string()
                    };
                    passed.push(format!("{parameter} {path}"));
                    declared.push(parameter);
                }
                mir::CPassing::Vector { .. } => unreachable!("only a result is passed as a vector"),
            }
        }
        let result = match c.result {
            None | Some(mir::CPassing::Memory { .. }) => "void".to_string(),
            Some(mir::CPassing::Register { extension }) => {
                let Some(mir::Passing::Register { class, .. }) = signature.result else {
                    unreachable!("C gives a scalar")
                };
                c_register_type(class, extension, true)
            }
            Some(mir::CPassing::Pieces { count, bits }) => {
                let pieces = vec![format!("i{bits}"); count as usize];
                format!("{{ {} }}", pieces.join(", "))
            }
            Some(mir::CPassing::Vector { count, bits }) => format!("<{count} x i{bits}>"),
        };
        let symbol = &*c.symbol;
        let callee = text::global(symbol);
        self.module.declare(symbol, || {
            format!("declare {result} {callee}({})\n\n", declared.join(", "))
        });
        let call = format!("call {result} {callee}({})", passed.join(", "));
        // A result C gives in memory or in pieces is read back as one
        // integer of that memory's width.
        let (size, align) = match c.result {
            None => {
                _ = writeln!(out, "  {call}{location}");
                return;
            }
            Some(mir::CPassing::Register { .. }) => {
                _ = writeln!(out, "  {name} = {call}{location}");
                return;
            }
            Some(mir::CPassing::Memory { size, align, .. }) => {
                _ = writeln!(out, "  {call}{location}");
                (size, align)
            }
            Some(mir::CPassing::Pieces { count, bits } | mir::CPassing::Vector { count, bits }) => {
                let size = u64::from(count * bits / 8);
                _ = writeln!(self.memory, "  {returned} = alloca [{size} x i8], align 16");
                _ = writeln!(
                    out,
                    "  {name}.c = {call}{location}\n  \
                     store {result} {name}.c, ptr {returned}, align 16{location}"
                );
                (size, 16)
            }
        };
        let Some(mir::Passing::Register { class, signed }) = signature.result else {
            unreachable!("C gives a scalar")
        };
        let width = (size * 8) as u32;
        let loaded = if width == class.bits() {
            name.to_string()
        } else {
            format!("{name}.w")
        };
        _ = writeln!(
            out,
            "  {loaded} = load i{width}, ptr {returned}, align {align}{location}"
        );
        if loaded != name {
            write_resized(out, name, &loaded, width, class.bits(), signed, location);
        }
    }

    /// Writes the calls that write `message` and where `span` is to the
    /// standard error and exit with `PANIC_EXIT_CODE`, then `unreachable`,
    /// with no newline after it. The text is known at compile time, so it is
    /// one string constant.
    fn write_panic(
        &mut self,
        out: &mut String,
        message: &[u8],
        span: Span,
        debug_scope: Id<mir::DebugScope>,
    ) {
        let location = self.location(span, debug_scope);
        let (file, at) = self.map.locate_in_declaration(self.body.declaration, span);
        let text = messages::panic_text(self.module.root, file, message, at);
        let string = self.module.add_string(&text);
        let (stderr, length, code) = (
            abi::STDERR.to_string(),
            text.len().to_string(),
            abi::PANIC_EXIT_CODE.to_string(),
        );
        let written: [&str; 3] = [&stderr, &string, &length];
        self.write_runtime_call(out, symbols::Runtime::PanicWrite, &written, &location);
        self.write_runtime_call(out, symbols::Runtime::PanicExit, &[&code], &location);
        out.push_str("  unreachable");
    }

    /// Writes the call of the runtime function `runtime` with `arguments`,
    /// each already LLVM text, one per parameter, after noting its
    /// declaration.
    fn write_runtime_call(
        &mut self,
        out: &mut String,
        runtime: symbols::Runtime,
        arguments: &[&str],
        location: &debug_info::DebugLocation,
    ) {
        let usize = mir::Class::integer(self.module.target.pointer_bits);
        let signature = mir::Signature::of_runtime(runtime, usize);
        assert_eq!(arguments.len(), signature.parameters.len(), "{runtime:?}");
        let callee = self
            .module
            .declare_function(runtime.signature().symbol, &signature);
        let (result, parameters) = peeper_types(&signature);
        let arguments = (parameters.iter().zip(arguments))
            .map(|(ty, value)| fmt::from_fn(move |out| write!(out, "{ty} {value}")));
        _ = writeln!(
            out,
            "  call {result} {callee}({}){location}",
            text::comma_separated(arguments)
        );
    }
}

/// Where a jump to each block goes: past each block that writes nothing
/// and only jumps on, such as an `if`'s join that ends a loop pass, or a
/// branch holding only `break`. The path checks keep these blocks in the
/// MIR; LLVM needs none of them. A jump into an endless loop of such blocks
/// stops on one of them.
fn jump_targets(body: &mir::Body) -> Vec<Id<mir::Block>> {
    let passed_through = |block: Id<mir::Block>| {
        let data = &body.blocks[block];
        let mir::Terminator::Jump(next) = data.terminator else {
            return None;
        };
        let writes =
            (body.lists.items(data.instructions)).any(|id| body.instructions[id].kind.runs());
        (!writes).then_some(next)
    };
    // Each block is followed once: a chain found is kept for every block on it.
    let mut targets: Vec<Option<Id<mir::Block>>> = vec![None; body.blocks.len()];
    let mut on_path = vec![false; body.blocks.len()];
    let mut path = Vec::new();
    for start in body.blocks.ids() {
        let mut block = start;
        let target = loop {
            if let Some(known) = targets[block.index()] {
                break known;
            }
            match passed_through(block) {
                Some(next) if !on_path[block.index()] => {
                    on_path[block.index()] = true;
                    path.push(block);
                    block = next;
                }
                _ => break block,
            }
        };
        for passed in path.drain(..) {
            on_path[passed.index()] = false;
            targets[passed.index()] = Some(target);
        }
        targets[start.index()] = Some(target);
    }
    (targets.into_iter())
        .map(|target| target.expect("each block was followed"))
        .collect()
}

/// By instruction, whether its value is read as a byte: by anything but a
/// `Branch`'s condition or a `Check`'s, which read a comparison's `i1`
/// (`Writer::write_truth`).
fn values_read(body: &mir::Body) -> Vec<bool> {
    let mut operands = Vec::new();
    for id in body.instructions.ids() {
        let kind = &body.instructions[id].kind;
        if !matches!(kind, mir::InstructionKind::Check { .. }) {
            kind.operands(|operand| operands.push(operand));
        }
        kind.accesses(|access| operands.extend(access.place.operands()));
    }
    for block in body.blocks.ids() {
        if let mir::Terminator::Return {
            value: Some(value), ..
        } = body.blocks[block].terminator
        {
            operands.push(value);
        }
    }
    let mut read = vec![false; body.instructions.len()];
    for operand in operands {
        if let mir::Operand::Value(id) = operand {
            read[id.index()] = true;
        }
    }
    read
}

/// The LLVM name of the address of `slot` of `body`: its `alloca`, or the
/// parameter it is when passed in memory (`Body::parameter_in_memory`).
fn slot_name(body: &mir::Body, slot: Id<mir::Slot>) -> String {
    match body.parameter_in_memory(slot) {
        Some(parameter) => format!("%a{parameter}"),
        None => format!("%s{}", slot.index()),
    }
}

/// `step` with a constant index as the offset it is, as `write_place`
/// writes it; `None` when it moves nowhere.
fn folded(step: mir::Step) -> Option<mir::Step> {
    let step = match step {
        mir::Step::Index {
            index: mir::Operand::Constant { bits, .. },
            size,
            ..
        } => mir::Step::Offset(bits[0] * size),
        step => step,
    };
    (step != mir::Step::Offset(0)).then_some(step)
}

/// Writes `value`, an integer of `from` bits, as one of `to` bits named
/// `name`, extended as `signed` says or cut, and gives its name; `value`
/// itself when the widths match.
fn write_resized(
    out: &mut String,
    name: &str,
    value: &str,
    from: u32,
    to: u32,
    signed: bool,
    location: &debug_info::DebugLocation,
) -> String {
    let instruction = match (from.cmp(&to), signed) {
        (std::cmp::Ordering::Equal, _) => return value.to_string(),
        (std::cmp::Ordering::Greater, _) => "trunc",
        (std::cmp::Ordering::Less, true) => "sext",
        (std::cmp::Ordering::Less, false) => "zext",
    };
    _ = writeln!(
        out,
        "  {name} = {instruction} i{from} {value} to i{to}{location}"
    );
    name.to_string()
}

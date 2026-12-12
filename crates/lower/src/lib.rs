//! Lowering checked THIR into the MIR of core concepts
//! (the `mir` crate, docs/feature-free-mir.md): the only phase after
//! checking that reads the checker's types. Every language feature is
//! written here as bytes, offsets, loads, stores and calls; nothing after
//! it names one.

mod aggregates;
mod c_abi;
mod equality;
mod expression;
mod statement;
#[cfg(test)]
mod tests;

use std::num::NonZeroU32;

use arena::Arena;
use arena::Id;
use arena::Lists;
use ids::DefId;
use model::layout;
use model::program;
use model::semantic_types;
use model::thir;
use rustc_hash::FxHashMap;
use source::Span;

/// The debug types made so far for the bodies of one type table, and the
/// language type each was made for, so each is made once.
#[derive(Default)]
pub struct TableDebugTypes {
    pub table: mir::DebugTypes,
    of_type: FxHashMap<semantic_types::TypeId, mir::DebugTypeId>,
}

/// Which slot holds each THIR variable the lowered code uses.
enum SlotOrder<'a> {
    /// A function's: slot `i` holds variable `i`.
    Function,
    /// A constant's: the sorted groups from
    /// `thir::Body::expression_variables`. Captures come before temporaries
    /// so the interpreter can reject an executed capture access.
    Constant {
        captures: &'a [Id<thir::Variable>],
        temporaries: &'a [Id<thir::Variable>],
    },
}

/// Lowers the body of the function of the type `function`, written in
/// `declaration`, for the target of `types`; `None` for a body with errors.
/// Its variables and result get debug types only given `debug_types`, the
/// compile's, which a debug build alone makes. `modules` names types and C
/// functions.
pub fn lower_function(
    body: &thir::Body,
    declaration: DefId,
    function: semantic_types::TypeId,
    types: &semantic_types::Types,
    modules: &[program::Module],
    debug_types: Option<&mut TableDebugTypes>,
) -> Option<mir::Body> {
    if body.has_errors {
        return None;
    }
    let semantic_types::Type::Function { result, .. } = types[function] else {
        unreachable!("a function body has a function type")
    };
    let function_block = Id::from_index(0);
    let span = body.blocks.span(function_block);
    let mut lowering = Lowering::new(
        body,
        declaration,
        SlotOrder::Function,
        result,
        types,
        modules,
        debug_types,
    );
    lowering.mir.signature = lowering.signature(function);
    lowering.mir.result_debug_type = (lowering.debug_types.is_some()
        && types.real(result) != semantic_types::TypeId::VOID)
        .then(|| lowering.debug_type(result, 0));
    lowering.add_scopes_and_slots()?;
    lowering.block = lowering.new_block(span);
    // A parameter passed in memory is the caller's copy already
    // (`Body::parameter_in_memory`).
    for index in 0..lowering.mir.signature.parameters.len() {
        let slot = Id::from_index(index);
        if let mir::Passing::Register { class, .. } = lowering.mir.signature.parameters[index] {
            let kind = mir::InstructionKind::Store {
                class,
                place: mir::Place::whole(slot),
                value: mir::Operand::Parameter(index as u32),
                holds_loans: !lowering.mir.slots[slot].holders.is_empty(),
            };
            lowering.emit(kind, lowering.mir.slots.span(slot));
        }
        lowering.declare(slot);
    }
    lowering.lower_block(function_block, 0)?; // the parameters are its variables too
    let end = Span::new(span.end as usize - 1, span.end as usize); // the `}`
    lowering.finish(mir::Terminator::FallOff(end));
    Some(lowering.mir)
}

/// Lowers the checked value expression `expression` of `body`, written in
/// `declaration`,
/// with no complete body around it: its `captures` and `temporaries`
/// (`SlotOrder::Constant`) are all its slots. `None` when its type is
/// invalid. `modules` as for `lower_function`; it runs only while
/// compiling, so it gets no debug types.
pub fn lower_constant(
    body: &thir::Body,
    declaration: DefId,
    expression: Id<thir::Expr>,
    captures: &[Id<thir::Variable>],
    temporaries: &[Id<thir::Variable>],
    types: &semantic_types::Types,
    modules: &[program::Module],
) -> Option<mir::Body> {
    let result = body.exprs[expression].ty;
    if result == semantic_types::TypeId::INVALID {
        return None;
    }
    let span = body.exprs.span(expression);
    let slot_order = SlotOrder::Constant {
        captures,
        temporaries,
    };
    let mut lowering = Lowering::new(body, declaration, slot_order, result, types, modules, None);
    lowering.mir.signature.result = lowering.result_passing(result);
    lowering
        .mir
        .debug_scopes
        .push(mir::DebugScope { parent: None }, span);
    for (index, &id) in captures.iter().chain(temporaries).enumerate() {
        let mut slot = lowering.variable_slot(&body.variables[id])?;
        // Evaluation rejects capture access only if it actually executes.
        slot.initialized |= index < captures.len();
        lowering.mir.slots.push(slot, body.variables.span(id));
    }
    lowering.variable_slots = lowering.mir.slots.len();
    lowering.block = lowering.new_block(span);
    let terminator = lowering.lower_return(Some(expression), span)?;
    lowering.finish(terminator);
    Some(lowering.mir)
}

struct Lowering<'t> {
    thir: &'t thir::Body,
    types: &'t semantic_types::Types,
    modules: &'t [program::Module],
    /// The compile's, in a debug build alone.
    debug_types: Option<&'t mut TableDebugTypes>,
    mir: mir::Body,
    block: Id<mir::Block>,            // the block being filled
    instructions: Vec<NonZeroU32>,    // that block's instructions so far
    debug_scope: Id<mir::DebugScope>, // the one new instructions are written in
    slot_order: SlotOrder<'t>,
    /// The prefix allocated from THIR variables; later slots are lowering's temporaries.
    variable_slots: usize,
    loops: Vec<Loop>, // the loops being lowered, innermost last
    /// The slots in scope, in the order declared: those of a block, from
    /// where it starts (`lower_block`), are the last.
    declared: Vec<Id<mir::Slot>>,
    /// In function bodies, the temporaries each variable keeps (THIR's
    /// `kept_by`): each joins `declared` just before its variable (`declare`),
    /// so it ends with it on every path. Const value expressions have no
    /// enclosing `let` or assignment that could keep their temporaries.
    kept: Vec<Vec<Id<mir::Slot>>>,
    usize: mir::Class, // the class of a pointer-wide integer
}

/// Where a loop's `continue` and `break` go, and where the slots they
/// leave start in `declared`.
struct Loop {
    next: Id<mir::Block>, // the start of the next pass
    exit: Id<mir::Block>,
    declared: usize,
}

/// What an expression gives: a register, the memory a value kept there
/// is in, or nothing.
#[derive(Clone, Debug)]
enum Value {
    Register(mir::Operand),
    Memory(mir::Place),
    /// Kept in memory at the place, read at the span out of a variable
    /// whose type moves: whoever takes the value marks it moved once its
    /// bytes are read (`put`, a method's receiver, an expression statement).
    Moving(mir::Place, Span),
    Nothing,
}

impl Value {
    fn register(&self) -> mir::Operand {
        match self {
            Value::Register(operand) => *operand,
            Value::Memory(_) | Value::Moving(..) | Value::Nothing => {
                unreachable!("the value is a register")
            }
        }
    }

    fn memory(self) -> mir::Place {
        match self {
            Value::Memory(place) => place,
            Value::Moving(..) => unreachable!("a value that moves is taken where it moves"),
            Value::Register(_) | Value::Nothing => unreachable!("the value is kept in memory"),
        }
    }
}

/// How deep the debug types of pointers, slices and structs follow the
/// source:
/// clang runs out of stack on debug types tens of thousands of nodes deep.
const DEEPEST_DEBUG_TYPE: u32 = 5_000;

impl<'t> Lowering<'t> {
    /// The lowering of `body`, whose value is of the type `result`, with
    /// no slots, scopes or blocks yet: `lower_function` and `lower_constant`
    /// each add their own.
    fn new(
        thir: &'t thir::Body,
        declaration: DefId,
        slot_order: SlotOrder<'t>,
        result: semantic_types::TypeId,
        types: &'t semantic_types::Types,
        modules: &'t [program::Module],
        debug_types: Option<&'t mut TableDebugTypes>,
    ) -> Lowering<'t> {
        Lowering {
            thir,
            types,
            modules,
            debug_types,
            mir: mir::Body {
                declaration,
                blocks: Arena::default(),
                instructions: Arena::default(),
                slots: Arena::default(),
                signature: mir::Signature {
                    parameters: Box::default(), // set by a function, once passing can be asked
                    result: None,
                    c: None,
                    origins: Box::default(),
                },
                returned: match &types[result] {
                    semantic_types::Type::Interface { .. } => Some("an interface holding"),
                    semantic_types::Type::Slice { .. } => Some("a slice of"),
                    _ if types.holds_loans(result).is_some() => Some("a reference into"),
                    _ => None,
                },
                debug_scopes: Arena::default(),
                result_debug_type: None, // set by a function, once a debug type can be made
                globals: Vec::new(),
                signatures: Vec::new(),
                lists: Lists::default(),
            },
            block: Id::from_index(0),
            instructions: Vec::new(),
            debug_scope: Id::from_index(0),
            slot_order,
            variable_slots: 0,
            loops: Vec::new(),
            declared: Vec::new(),
            kept: Vec::new(),
            usize: mir::Class::integer(types.target.pointer_bits),
        }
    }

    /// A function body's debug scopes and slots: debug scope `i` for THIR
    /// block `i`, and slot `i` for THIR variable `i`, in its block's scope
    /// and with its debug type when it has a name; with the temporaries each
    /// variable keeps (`kept`). `None` for a variable whose type is invalid.
    fn add_scopes_and_slots(&mut self) -> Option<()> {
        let body = self.thir;
        for block in body.blocks.ids() {
            let parent = body.blocks[block]
                .parent
                .map(|parent| Id::from_index(parent.index()));
            self.mir
                .debug_scopes
                .push(mir::DebugScope { parent }, body.blocks.span(block));
        }
        for id in body.variables.ids() {
            let variable = &body.variables[id];
            let mut slot = self.variable_slot(variable)?;
            if self.debug_types.is_some() && variable.name.is_some() {
                slot.debug_type = Some(self.debug_type(self.types.real(variable.ty), 0));
            }
            slot.debug_scope = Id::from_index(variable.scope.index());
            self.mir.slots.push(slot, body.variables.span(id));
        }
        self.variable_slots = self.mir.slots.len();
        self.kept = vec![Vec::new(); body.variables.len()];
        for id in body.exprs.ids() {
            if let thir::ExprKind::Temporary {
                variable,
                kept_by: Some(kept_by),
                ..
            } = body.exprs[id].kind
            {
                self.kept[kept_by.index()].push(Id::from_index(variable.index()));
            }
        }
        Some(())
    }

    /// The slot of `variable`, in the first debug scope and without a debug
    /// type, which a function's slots then get; `None` for a variable whose
    /// type is invalid.
    fn variable_slot(&mut self, variable: &thir::Variable) -> Option<mir::Slot> {
        if variable.ty == semantic_types::TypeId::INVALID {
            return None;
        }
        let ty = self.types.real(variable.ty);
        let (size, align) = layout::layout(self.types, ty);
        Some(mir::Slot {
            size,
            align,
            holders: self.holders(ty).into(),
            debug_type: None,
            debug_scope: self.debug_scope,
            mutable: variable.mutable,
            initialized: variable.initialized,
            name: variable.name.clone(),
        })
    }

    fn slot_of(&self, variable: Id<thir::Variable>) -> Id<mir::Slot> {
        let index = match self.slot_order {
            SlotOrder::Function => variable.index(),
            SlotOrder::Constant {
                captures,
                temporaries,
            } => match captures.binary_search(&variable) {
                Ok(index) => index,
                Err(_) => {
                    captures.len()
                        + temporaries
                            .binary_search(&variable)
                            .expect("a variable used by the expression has a slot")
                }
            },
        };
        Id::from_index(index)
    }

    /// A new block starting at `span`; `finish` gives it its instructions and
    /// terminator.
    fn new_block(&mut self, span: Span) -> Id<mir::Block> {
        let block = mir::Block {
            instructions: arena::List::EMPTY,
            terminator: mir::Terminator::FallOff(span), // replaced by `finish`
            debug_scope: self.debug_scope,
        };
        self.mir.blocks.push(block, span)
    }

    /// Ends the block being filled with `terminator`, which leaves it for
    /// good (a `return`, a jump out, a panic): what follows, which nothing
    /// reaches, still gets a block.
    fn finish_and_leave(&mut self, terminator: mir::Terminator, span: Span) {
        self.finish(terminator);
        self.block = self.new_block(span);
    }

    /// Ends the block being filled with `terminator`.
    fn finish(&mut self, terminator: mir::Terminator) {
        let instructions = self.mir.lists.add(&self.instructions);
        self.instructions.clear();
        self.mir.blocks[self.block] = mir::Block {
            instructions,
            terminator,
            debug_scope: self.debug_scope,
        };
    }

    /// Adds an instruction to the block being filled and gives its value.
    #[inline(always)]
    fn emit(&mut self, kind: mir::InstructionKind, span: Span) -> mir::Operand {
        let instruction = self.mir.instructions.push(
            mir::Instruction {
                kind,
                debug_scope: self.debug_scope,
            },
            span,
        );
        self.instructions.push(instruction.into());
        mir::Operand::Value(instruction)
    }

    /// Adds `left operation right` on values of the type `integer`, cut
    /// back to its width when the operation may carry past it (`narrow`).
    fn arithmetic(
        &mut self,
        operation: mir::IntegerOp,
        integer: semantic_types::Integer,
        left: mir::Operand,
        right: mir::Operand,
        span: Span,
    ) -> mir::Operand {
        let class = mir::Class::integer(integer.bits);
        let result = self.integer(operation, class, left, right, span);
        match operation {
            // A narrow type's lowest value over -1 is its highest plus one:
            // it fits the class, not the type.
            mir::IntegerOp::Add
            | mir::IntegerOp::Subtract
            | mir::IntegerOp::Multiply
            | mir::IntegerOp::ShiftLeft
            | mir::IntegerOp::SignedDivide => self.narrow(result, integer, span),
            _ => result,
        }
    }

    /// Adds `left operation right` in `class`, whose width the result fits
    /// (a counter's, or an operation that cannot carry past the width).
    fn integer(
        &mut self,
        operation: mir::IntegerOp,
        class: mir::Class,
        left: mir::Operand,
        right: mir::Operand,
        span: Span,
    ) -> mir::Operand {
        let kind = mir::InstructionKind::Integer {
            operation,
            class,
            left,
            right,
        };
        self.emit(kind, span)
    }

    /// Adds `left comparison right` on operands of `class`; gives an `I8`.
    fn compare(
        &mut self,
        comparison: mir::Comparison,
        class: mir::Class,
        left: mir::Operand,
        right: mir::Operand,
        span: Span,
    ) -> mir::Operand {
        let kind = mir::InstructionKind::Compare {
            comparison,
            class,
            left,
            right,
        };
        self.emit(kind, span)
    }

    /// Stops the program with "panic: `message`" when `failed`, an `I8`
    /// written at `span`, is not 0.
    fn emit_check(&mut self, failed: mir::Operand, message: &str, span: Span) {
        let kind = mir::InstructionKind::Check {
            failed,
            message: message.into(),
        };
        self.emit(kind, span);
    }

    fn load(&mut self, class: mir::Class, place: mir::Place, span: Span) -> mir::Operand {
        self.emit(mir::InstructionKind::Load { class, place }, span)
    }

    /// Stores `value`, which holds no loan: a number, a flag, a length, a
    /// method table or a raw pointer.
    fn store(&mut self, class: mir::Class, place: mir::Place, value: mir::Operand, span: Span) {
        let kind = mir::InstructionKind::Store {
            class,
            place,
            value,
            holds_loans: false,
        };
        self.emit(kind, span);
    }

    /// Stores `value`, a reference or the address word of a slice or
    /// interface, whose loan the loan check follows.
    fn store_reference(&mut self, place: mir::Place, value: mir::Operand, span: Span) {
        let kind = mir::InstructionKind::Store {
            class: mir::Class::Pointer,
            place,
            value,
            holds_loans: true,
        };
        self.emit(kind, span);
    }

    /// Puts `value`, of the type `ty`, at `place`: a store, or a copy of
    /// the bytes of a value kept in memory. Nothing when the value is
    /// already there.
    fn put(&mut self, place: mir::Place, value: Value, ty: semantic_types::TypeId, span: Span) {
        let (from, moved_at) = match value {
            Value::Register(value) => {
                if self.types.holds_loans(ty).is_some() {
                    self.store_reference(place, value, span);
                } else {
                    let class = self.class(ty).expect("a register has a class");
                    self.store(class, place, value, span);
                }
                return;
            }
            Value::Memory(from) => (from, None),
            Value::Moving(from, read) => (from, Some(read)),
            Value::Nothing => unreachable!("only a value is put somewhere"),
        };
        if from == place {
            return; // `a = a`: the bytes are already there
        }
        let (size, _) = layout::layout(self.types, ty);
        let kind = mir::InstructionKind::Copy {
            to: place,
            from: from.clone(),
            size,
            holds_loans: self.types.holds_loans(ty).is_some(),
        };
        self.emit(kind, span);
        if let Some(read) = moved_at {
            self.mark_moved(from, ty, read);
        }
    }

    /// `value`, of the type `ty`, as it is now: one in memory, or moving out
    /// of a variable, is copied into a temporary when `called_later`, as a
    /// call that runs before it is read could change it.
    fn settled(
        &mut self,
        value: Value,
        ty: semantic_types::TypeId,
        called_later: bool,
        span: Span,
    ) -> Value {
        match value {
            Value::Memory(_) | Value::Moving(..) if called_later => {
                let copy = mir::Place::whole(self.temporary(ty, span));
                self.put(copy.clone(), value, ty, span);
                Value::Memory(copy)
            }
            value => value,
        }
    }

    /// The value of the type `ty` read at `place`, at `span`: a load,
    /// marked moved when it moves out, or the place itself for a value kept
    /// in memory, `Moving` when it moves out. A value read out of one of
    /// lowering's temporaries moves nothing: nothing reads the temporary
    /// again.
    fn read(&mut self, place: mir::Place, ty: semantic_types::TypeId, span: Span) -> Value {
        let moves = self.moves_out(&place, ty);
        let Some(class) = self.class(ty) else {
            return if moves {
                Value::Moving(place, span)
            } else {
                Value::Memory(place)
            };
        };
        let value = self.load(class, place.clone(), span);
        if moves {
            self.mark_moved(place, ty, span);
        }
        Value::Register(value)
    }

    /// Whether reading the value of the type `ty` at `place` moves it out:
    /// it does not copy, and it is not in one of lowering's temporaries,
    /// which nothing reads again.
    fn moves_out(&self, place: &mir::Place, ty: semantic_types::TypeId) -> bool {
        !self.types.is_copy(ty) && !self.in_temporary_slot(place)
    }

    /// Whether `place` is in one of lowering's temporaries, which nothing
    /// but the expression that made it reads.
    fn in_temporary_slot(&self, place: &mir::Place) -> bool {
        matches!(place.root, mir::Root::Slot(slot) if slot.index() >= self.variable_slots)
    }

    /// `Moved` for the value of the type `ty`, which moves, just read at
    /// `place` at `span`.
    fn mark_moved(&mut self, place: mir::Place, ty: semantic_types::TypeId, span: Span) {
        // As the checker lends one again (`ThirBuilder::reborrow`).
        let lent_again = (self.types[ty].borrows() == Some(true)).then(|| {
            if self.types[ty].is_slice_shaped() {
                "[..]"
            } else {
                ".*"
            }
        });
        let (size, _) = layout::layout(self.types, ty);
        let kind = mir::InstructionKind::Moved {
            place,
            size,
            lent_again,
        };
        self.emit(kind, span);
    }

    /// A new slot for a value of the type `ty` made at `span`, in scope
    /// until the statement ends (`declared`).
    fn temporary(&mut self, ty: semantic_types::TypeId, span: Span) -> Id<mir::Slot> {
        let (size, align) = layout::layout(self.types, ty);
        let holders = self.holders(ty).into();
        let slot = self.hidden_slot(size, align, holders, span);
        self.declared.push(slot);
        slot
    }

    /// A new slot holding one register of `class`, in scope until the
    /// statement ends.
    fn register_slot(&mut self, class: mir::Class, span: Span) -> Id<mir::Slot> {
        let size = class.bytes(self.types.target.pointer_bytes());
        let slot = self.hidden_slot(size, size.min(16), Box::default(), span);
        self.declared.push(slot);
        slot
    }

    /// A new slot of `size` bytes with no name, declared by whoever asks.
    fn hidden_slot(
        &mut self,
        size: u64,
        align: u64,
        holders: Box<[mir::Holder]>,
        span: Span,
    ) -> Id<mir::Slot> {
        self.mir.slots.push(
            mir::Slot {
                size,
                align,
                holders,
                debug_type: None,
                debug_scope: self.debug_scope,
                mutable: true,
                initialized: true,
                name: None,
            },
            span,
        )
    }

    /// Adds read-only data and gives its operand.
    fn global(&mut self, global: mir::Global) -> mir::Operand {
        self.mir.globals.push(global);
        mir::Operand::Global((self.mir.globals.len() - 1) as u32)
    }

    /// The class of a value of the type `ty`, or `None` for a value kept
    /// in memory. Two words, a record and a repeat are kept in memory however
    /// small: LLVM splits a value of such a type into one operation per
    /// part, so a big array as one value made clang slow, then crash; the
    /// interpreter copies such a value as its bytes.
    fn class(&self, ty: semantic_types::TypeId) -> Option<mir::Class> {
        match self.types.representation(ty) {
            Some(&layout::Representation::Register(class)) => Some(class),
            Some(
                layout::Representation::TwoWords { .. }
                | layout::Representation::Record { .. }
                | layout::Representation::Repeat { .. }
                | layout::Representation::Variants { .. },
            ) => None,
            Some(layout::Representation::Nothing) | None => unreachable!("no value has this type"),
        }
    }

    /// How a value of the type `ty` is passed to or from a function.
    fn passing(&self, ty: semantic_types::TypeId) -> mir::Passing {
        let ty = self.types.real(ty);
        if let Some(class) = self.class(ty) {
            return mir::Passing::Register {
                class,
                signed: matches!(
                    self.types[ty],
                    semantic_types::Type::Integer(semantic_types::Integer { signed: true, .. })
                ),
            };
        }
        let (size, align) = layout::layout(self.types, ty);
        mir::Passing::Memory { size, align }
    }

    /// How a function's result of the type `result` is given; `None` for
    /// none.
    fn result_passing(&self, result: semantic_types::TypeId) -> Option<mir::Passing> {
        (self.types.real(result) != semantic_types::TypeId::VOID).then(|| self.passing(result))
    }

    /// How a Peeper function of the type `function` is passed its
    /// parameters and gives its result.
    fn signature(&self, function: semantic_types::TypeId) -> mir::Signature {
        let semantic_types::Type::Function {
            parameters,
            result,
            origins,
            ..
        } = &self.types[function]
        else {
            unreachable!("a signature is a function type's")
        };
        mir::Signature {
            parameters: parameters.iter().map(|&ty| self.passing(ty)).collect(),
            result: self.result_passing(*result),
            c: None,
            origins: origins.clone(),
        }
    }

    /// The pointers in a value of the type `ty` that may hold a loan, with
    /// the words a message names each by: a reference, a slice, an
    /// interface reference or an owned interface (on the value it took) is
    /// one, at its start; a struct's fields' and an array's elements' are
    /// each at theirs, and each case's payload's are at the payload's, in
    /// order of where they are, as the cases share those bytes.
    fn holders(&self, ty: semantic_types::TypeId) -> Vec<mir::Holder> {
        let mut holders = Vec::new();
        self.add_holders(ty, 0, &mut holders);
        holders
    }

    fn add_holders(&self, ty: semantic_types::TypeId, at: u64, holders: &mut Vec<mir::Holder>) {
        let ty = self.types.real(ty);
        // A struct holding another twice has 2^depth fields, so a type with
        // no holders is not walked.
        if self.types.holders_in(ty) == 0 {
            return;
        }
        // A value with holders that is one register or two words is one
        // holder: a reference, or a slice or interface.
        let words = match self.types.representation(ty) {
            Some(layout::Representation::Record {
                fields, offsets, ..
            }) => {
                for (&field, &offset) in fields.iter().zip(offsets) {
                    self.add_holders(field, at + offset, holders);
                }
                return;
            }
            Some(&layout::Representation::Repeat { base, count }) => {
                let (size, _) = layout::layout(self.types, base);
                let count = count.expect("only a type whose lengths are all known is laid out");
                for index in 0..count {
                    self.add_holders(base, at + index * size, holders);
                }
                return;
            }
            Some(layout::Representation::TwoWords {
                second: layout::SecondWord::Length,
            }) => &mir::SLICE_WORDS,
            Some(
                layout::Representation::Register(_)
                | layout::Representation::TwoWords {
                    second: layout::SecondWord::Table,
                },
            ) => &mir::REFERENCE_WORDS,
            Some(layout::Representation::Variants {
                payloads,
                payload_offset,
                ..
            }) => {
                let first = holders.len();
                for &payload in payloads.iter().flatten() {
                    self.add_holders(payload, at + payload_offset, holders);
                }
                holders[first..].sort_by_key(|holder| holder.offset);
                return;
            }
            Some(layout::Representation::Nothing) | None => {
                unreachable!("a type with holders has values")
            }
        };
        holders.push(mir::Holder { offset: at, words });
    }

    /// The debug type of the language type `ty`, made once per program;
    /// `depth` pointers, slices and structs in from the type a variable or
    /// result has.
    /// The compile's debug types, which only a debug build asks for.
    fn debug_table(&mut self) -> &mut TableDebugTypes {
        (self.debug_types.as_deref_mut()).expect("debug types are made in a debug build")
    }

    fn debug_type(&mut self, ty: semantic_types::TypeId, depth: u32) -> mir::DebugTypeId {
        let ty = self.types.real(ty);
        if let Some(&id) = self.debug_table().of_type.get(&ty) {
            return id;
        }
        let pointer_bits = self.types.target.pointer_bits;
        let basic = |name: &str, bits: u32, encoding: &'static str| mir::DebugType::Basic {
            name: name.into(),
            bits,
            encoding,
        };
        let debug_type = match &self.types[ty] {
            semantic_types::Type::Bool => basic("bool", 8, "DW_ATE_boolean"),
            semantic_types::Type::Integer(integer) => {
                let encoding = if integer.signed {
                    "DW_ATE_signed"
                } else {
                    "DW_ATE_unsigned"
                };
                basic(&integer.to_string(), integer.bits, encoding)
            }
            semantic_types::Type::Float(semantic_types::Float::F32) => {
                basic("f32", 32, "DW_ATE_float")
            }
            semantic_types::Type::Float(semantic_types::Float::F64) => {
                basic("f64", 64, "DW_ATE_float")
            }
            semantic_types::Type::CString => {
                let char = (self.debug_table().table).push(basic("char", 8, "DW_ATE_signed_char"));
                mir::DebugType::Pointer {
                    name: "cstr".into(),
                    to: Some(char),
                }
            }
            semantic_types::Type::Reference { .. } | semantic_types::Type::RawPointer { .. } => {
                let to = match self.types[ty].pointee() {
                    // A struct with an error: this output is never linked.
                    Some(pointee)
                        if matches!(self.types[pointee], semantic_types::Type::Named { .. }) =>
                    {
                        None
                    }
                    // shortcut: past `DEEPEST_DEBUG_TYPE` a debugger sees an
                    // untyped pointer, or a struct with no fields.
                    Some(_) if depth == DEEPEST_DEBUG_TYPE => None,
                    // Pointers break a flat array, so they nest as deep as
                    // the source does.
                    Some(pointee) => {
                        Some(source::grow_stack(|| self.debug_type(pointee, depth + 1)))
                    }
                    None => None, // `rawptr`
                };
                mir::DebugType::Pointer {
                    name: "".into(),
                    to,
                }
            }
            semantic_types::Type::Slice { .. } | semantic_types::Type::Str => {
                // A `&str` views bytes.
                let element = self.types[ty]
                    .elements()
                    .map_or(semantic_types::TypeId::U8, |(element, _)| element);
                // As a pointer's: a slice of slices nests as deep as the
                // source does.
                let base = (depth < DEEPEST_DEBUG_TYPE)
                    .then(|| source::grow_stack(|| self.debug_type(element, depth + 1)));
                let pointer = mir::DebugType::Pointer {
                    name: "".into(),
                    to: base,
                };
                let pointer = self.debug_table().table.push(pointer);
                let usize = basic("usize", pointer_bits, "DW_ATE_unsigned");
                let usize = self.debug_table().table.push(usize);
                self.debug_two_words(ty, [("ptr", pointer), ("len", usize)])
            }
            // Its address and its methods' table, neither of a known type.
            semantic_types::Type::InterfaceReference { .. }
            | semantic_types::Type::Interface { .. } => {
                let pointer = mir::DebugType::Pointer {
                    name: "".into(),
                    to: None,
                };
                let pointer = self.debug_table().table.push(pointer);
                self.debug_two_words(ty, [("ptr", pointer), ("table", pointer)])
            }
            // One node with a range per level, as C's debug info has.
            semantic_types::Type::Array { .. } => {
                let Some(&layout::Representation::Repeat { base, .. }) =
                    self.types.representation(ty)
                else {
                    unreachable!("an array is a repeat")
                };
                // Its base is no array: a pointer, slice or struct in it
                // counts the depth.
                let element = self.debug_type(base, depth);
                let lengths = (self.types.array_lengths(ty))
                    .map(semantic_types::CheckedConstant::laid_out_length)
                    .collect();
                let (size, _) = layout::layout(self.types, ty);
                mir::DebugType::Array {
                    element,
                    size,
                    lengths,
                }
            }
            semantic_types::Type::Struct { .. } => {
                let members = self.types.members(ty).expect("a struct has members");
                // A generic struct's copy as written: `Box<i32>`.
                let name = model::program::type_text(self.modules, self.types, ty);
                let names = model::program::field_names(self.modules, members.definition);
                let fields: Vec<(String, u64, semantic_types::TypeId)> = (names
                    .zip(members.offsets.iter().zip(members.fields)))
                .map(|(name, (&offset, &field))| (name.to_string(), offset, field))
                .collect();
                return self.debug_struct(ty, &name, &fields, depth);
            }
            // Its tag, then each payload as a member at the payload's place,
            // named by its case, as C's debug info shows a union.
            semantic_types::Type::Enum { definition, .. } => {
                let name = model::program::type_text(self.modules, self.types, ty);
                let (tag, payload_offset) = layout::enum_placed(self.types, ty);
                let payloads = self.types.payloads(ty).expect("an enum has payloads");
                let entry = model::program::entry(self.modules, *definition);
                let file = &self.modules[definition.module.index()].ast.file;
                let cases = entry.cases().expect("an enum has cases");
                let fields: Vec<(String, u64, semantic_types::TypeId)> =
                    std::iter::once(("case".to_string(), 0, tag))
                        .chain((cases.iter().zip(payloads)).filter_map(|(case, payload)| {
                            Some((case.text(file).to_string(), payload_offset, (*payload)?))
                        }))
                        .collect();
                return self.debug_struct(ty, &name, &fields, depth);
            }
            // As an enum's: its tag, then its value at the payload's place.
            &semantic_types::Type::Optional { value } => {
                let name = model::program::type_text(self.modules, self.types, ty);
                let (tag, payload_offset) = layout::enum_placed(self.types, ty);
                let fields = [
                    ("case".to_string(), 0, tag),
                    ("value".to_string(), payload_offset, value),
                ];
                return self.debug_struct(ty, &name, &fields, depth);
            }
            // Its parts named as `t.0` reads them.
            semantic_types::Type::Tuple { parts } => {
                let name = model::program::type_text(self.modules, self.types, ty);
                let fields: Vec<(String, u64, semantic_types::TypeId)> = (0..parts.len())
                    .map(|index| {
                        let (offset, part) = layout::part_placed(self.types, ty, index as u64);
                        (index.to_string(), offset, part)
                    })
                    .collect();
                return self.debug_struct(ty, &name, &fields, depth);
            }
            semantic_types::Type::Range { element } => {
                let semantic_types::Type::Integer(integer) = self.types[*element] else {
                    unreachable!("a range is of integers")
                };
                let name = format!("{}[{integer}]", semantic_types::builtin::RANGE);
                let fields: Vec<(String, u64, semantic_types::TypeId)> =
                    (self.types.range_fields(*element).into_iter().enumerate())
                        .map(|(index, (field, field_type))| {
                            let (offset, _) = layout::part_placed(self.types, ty, index as u64);
                            (field.to_string(), offset, field_type)
                        })
                        .collect();
                return self.debug_struct(ty, &name, &fields, depth);
            }
            semantic_types::Type::Invalid
            | semantic_types::Type::Void
            | semantic_types::Type::Never
            | semantic_types::Type::Function { .. }
            | semantic_types::Type::Named { .. }
            | semantic_types::Type::Parameter { .. }
            | semantic_types::Type::Undecided => {
                unreachable!("no value has this type: a copy's types are known")
            }
            semantic_types::Type::Alias { .. } => unreachable!("indexing looks through aliases"),
        };
        let id = self.debug_table().table.push(debug_type);
        self.debug_table().of_type.insert(ty, id);
        id
    }

    /// The debug type of `ty`, a value of two words, with each word's name
    /// and debug type.
    fn debug_two_words(
        &self,
        ty: semantic_types::TypeId,
        words: [(&str, mir::DebugTypeId); 2],
    ) -> mir::DebugType {
        let name = model::program::type_text(self.modules, self.types, ty);
        let members = (words.into_iter().enumerate())
            .map(|(index, (word, debug_type))| mir::DebugMember {
                name: word.into(),
                offset: layout::part_placed(self.types, ty, index as u64).0,
                ty: debug_type,
            })
            .collect();
        mir::DebugType::Composite {
            name: name.into(),
            size: layout::layout(self.types, ty).0,
            members,
        }
    }

    /// The debug type of the struct, range or enum `name`, of type `ty`,
    /// with `fields`, each with where it is: its number comes before its
    /// members, as a `*T` field may reach it again.
    fn debug_struct(
        &mut self,
        ty: semantic_types::TypeId,
        name: &str,
        fields: &[(String, u64, semantic_types::TypeId)],
        depth: u32,
    ) -> mir::DebugTypeId {
        let composite = self.debug_table().table.reserve();
        self.debug_table().of_type.insert(ty, composite);
        let (size, _) = layout::layout(self.types, ty);
        let mut members = Vec::with_capacity(fields.len());
        if depth < DEEPEST_DEBUG_TYPE {
            for (field_name, offset, field) in fields {
                let offset = *offset;
                // Structs hold structs as deep as the declarations nest.
                let base = source::grow_stack(|| self.debug_type(*field, depth + 1));
                members.push(mir::DebugMember {
                    name: field_name.as_str().into(),
                    offset,
                    ty: base,
                });
            }
        }
        let debug_type = mir::DebugType::Composite {
            name: name.into(),
            size,
            members: members.into(),
        };
        self.debug_table().table.define(composite, debug_type);
        composite
    }

    /// Field `index` of the struct or range value of type `ty` at `place`:
    /// where it is, and its type.
    fn field(
        &self,
        place: mir::Place,
        ty: semantic_types::TypeId,
        index: usize,
    ) -> (mir::Place, semantic_types::TypeId) {
        let (offset, field) = layout::part_placed(self.types, ty, index as u64);
        (
            place.then(mir::Step::Offset(offset)),
            self.types.real(field),
        )
    }

    /// The second word of a two-word value at `place`: a slice's length,
    /// an interface value's table (the first word is the address).
    fn second_word(&self, place: mir::Place) -> mir::Place {
        place.then(mir::Step::Offset(self.types.target.pointer_bytes()))
    }
}

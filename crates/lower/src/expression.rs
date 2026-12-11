//! Lowering expressions: constants, places, operators, conversions, calls,
//! borrows, and the short-circuit `&&` and `||`.

use arena::Id;
use bigint::Limbs;
use mir::constant;
use model::arithmetic;
use model::layout;
use model::semantic_types;
use model::thir;
use runtime_abi::messages;
use source::Span;
use tree::operators;

use crate::Lowering;
use crate::Value;
use crate::c_abi;

/// The length of what an index or a slice is taken of: an array's, from
/// its type, or a slice's, read when the program runs.
#[derive(Clone, Copy)]
pub(super) enum Length {
    Known(u64),
    Read(mir::Operand),
}

impl Lowering<'_> {
    /// The value of `expression`, computed in the block being filled.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    pub(super) fn lower_expr(&mut self, expression: Id<thir::Expr>) -> Option<Value> {
        // A long chain of operators, calls or parentheses is a deep recursion.
        source::grow_stack(|| {
            let span = self.thir.exprs.span(expression);
            let thir::Expr { ty, kind } = &self.thir.exprs[expression];
            let ty = self.types.real(*ty);
            Some(match kind {
                _ if ty == semantic_types::TypeId::INVALID => return None,
                thir::ExprKind::Invalid => {
                    unreachable!("a body with an invalid value has errors and is not lowered")
                }
                thir::ExprKind::Undecided => {
                    unreachable!("only a generic declaration's own check, never lowered, has it")
                }
                thir::ExprKind::Constant(constant::Value::Bytes(_))
                    if ty == semantic_types::TypeId::STR =>
                {
                    self.in_temporary(expression, ty, span)?
                }
                // shortcut: each use writes the whole aggregate into a
                // temporary, so `Table[i]` in a loop costs the table's size
                // each pass; keep the payload once in read-only data, as
                // strings are, when a program needs big constant tables.
                thir::ExprKind::Constant(constant::Value::Aggregate(_)) => {
                    self.in_temporary(expression, ty, span)?
                }
                thir::ExprKind::Constant(value) => self.constant(value, ty, span),
                thir::ExprKind::Variable(variable) => {
                    self.read(mir::Place::whole(self.slot_of(*variable)), ty, span)
                }
                thir::ExprKind::Temporary { .. }
                | thir::ExprKind::Field { .. }
                | thir::ExprKind::Dereference(_)
                | thir::ExprKind::Index { .. } => {
                    let place = self.place_of(expression, true)?;
                    self.read(place, ty, span)
                }
                thir::ExprKind::Part { value, place } => {
                    self.lower_part(*value, *place, ty, span)?
                }
                thir::ExprKind::IsCase { value, case } => {
                    let enum_type = self.types.real(self.thir.exprs[*value].ty);
                    let (tag, _) = layout::enum_placed(self.types, enum_type);
                    let class = self.class(tag).expect("a tag is an integer");
                    let place = self.place_of(*value, true)?;
                    let read = self.load(class, place, span);
                    let compare = mir::InstructionKind::Compare {
                        comparison: mir::Comparison::Equal,
                        class,
                        left: read,
                        right: mir::Operand::integer(class, u64::from(*case)),
                    };
                    Value::Register(self.emit(compare, span))
                }
                thir::ExprKind::Length(value) => self.lower_length(*value, span)?,
                thir::ExprKind::OrElse {
                    holds,
                    value,
                    fallback,
                } => self.lower_or_else(*holds, *value, *fallback, ty, span)?,
                thir::ExprKind::Binary {
                    op: op @ (operators::BinaryOp::LogicalAnd | operators::BinaryOp::LogicalOr),
                    left,
                    right,
                } => self.lower_short_circuit(*op, *left, *right, span)?,
                thir::ExprKind::Binary {
                    op: op @ (operators::BinaryOp::EqualTo | operators::BinaryOp::NotEqualTo),
                    left,
                    right,
                } if !self.types[self.types.real(self.thir.exprs[*left].ty)].compares_held() => {
                    self.lower_equal_in_memory(*op, *left, *right, span)?
                }
                thir::ExprKind::Binary { op, left, right } => {
                    let left_type = self.types.real(self.thir.exprs[*left].ty);
                    let right_type = self.types.real(self.thir.exprs[*right].ty);
                    let left = self.lower_expr(*left)?.register();
                    let right = self.lower_expr(*right)?.register();
                    Value::Register(self.binary(*op, left_type, right_type, left, right, span))
                }
                thir::ExprKind::Unary { op, value } => self.lower_unary(*op, *value, ty, span)?,
                thir::ExprKind::Convert(value) => self.lower_convert(*value, ty, span)?,
                thir::ExprKind::Call {
                    callee,
                    signature,
                    arguments,
                } => self.lower_call(*callee, *signature, *arguments, ty, None, span)?,
                thir::ExprKind::Borrow(borrowed) if self.class(ty).is_some() => {
                    let Some(mutable) = self.types[ty].borrows() else {
                        unreachable!("a borrow's type is a reference, slice or interface reference")
                    };
                    let place = self.place_of(*borrowed, false)?;
                    let borrowed_type = self.types.real(self.thir.exprs[*borrowed].ty);
                    let (size, _) = layout::layout(self.types, borrowed_type);
                    Value::Register(self.borrow(
                        place,
                        Some(size),
                        mutable,
                        &mir::REFERENCE_WORDS,
                        span,
                    ))
                }
                thir::ExprKind::ToInterface { .. }
                | thir::ExprKind::Variant { .. }
                | thir::ExprKind::RecordLiteral(_)
                | thir::ExprKind::ArrayLiteral(_)
                | thir::ExprKind::Range { .. }
                | thir::ExprKind::Borrow(_)
                | thir::ExprKind::Slice { .. } => self.in_temporary(expression, ty, span)?,
                thir::ExprKind::Address(addressed) => {
                    let place = self.place_of(*addressed, false)?;
                    let addressed_type = self.types.real(self.thir.exprs[*addressed].ty);
                    let (size, _) = layout::layout(self.types, addressed_type);
                    Value::Register(self.emit(mir::InstructionKind::Address { place, size }, span))
                }
                thir::ExprKind::Block(block) => {
                    self.lower_block(*block, self.declared.len())?;
                    Value::Nothing
                }
            })
        })
    }

    /// The part at `place` of `value`, of the type `ty`, read where it is
    /// and moving nothing: what holds the pattern that reads it moves the
    /// whole value once its names are set (`destructure::with_whole_moved`).
    fn lower_part(
        &mut self,
        value: Id<thir::Expr>,
        place: u64,
        ty: semantic_types::TypeId,
        span: Span,
    ) -> Option<Value> {
        let whole_type = self.types.real(self.thir.exprs[value].ty);
        let (offset, _) = layout::part_placed(self.types, whole_type, place);
        let part = self.place_of(value, true)?.then(mir::Step::Offset(offset));
        Some(match self.class(ty) {
            Some(class) => Value::Register(self.load(class, part, span)),
            None => Value::Memory(part),
        })
    }

    /// The value of `expression`, of the type `ty`, built in a new
    /// temporary by `lower_into`, which builds each kind `lower_expr` sends
    /// here at a place (a kind it does not would come back here).
    fn in_temporary(
        &mut self,
        expression: Id<thir::Expr>,
        ty: semantic_types::TypeId,
        span: Span,
    ) -> Option<Value> {
        let slot = self.temporary(ty, span);
        self.lower_into(expression, mir::Place::whole(slot))?;
        Some(Value::Memory(mir::Place::whole(slot)))
    }

    /// The constant `value`, of the type `ty`, as a register; a `&str` is
    /// in memory (`lower_into`).
    fn constant(
        &mut self,
        value: &constant::Value,
        ty: semantic_types::TypeId,
        span: Span,
    ) -> Value {
        match value {
            constant::Value::Bool(value) => {
                Value::Register(mir::Operand::integer(mir::Class::I8, u64::from(*value)))
            }
            constant::Value::Integer(limbs) => {
                let semantic_types::Type::Integer(integer) = self.types[ty] else {
                    unreachable!("an integer constant has an integer type")
                };
                Value::Register(self.integer_operand(integer, limbs, span))
            }
            constant::Value::Float(bits) => Value::Register(match self.types[ty] {
                semantic_types::Type::Float(semantic_types::Float::F32) => {
                    let bits = (f64::from_bits(*bits) as f32).to_bits();
                    mir::Operand::integer(mir::Class::F32, u64::from(bits))
                }
                _ => mir::Operand::integer(mir::Class::F64, *bits),
            }),
            constant::Value::Null => Value::Register(mir::Operand::integer(mir::Class::Pointer, 0)),
            constant::Value::Bytes(bytes) => {
                // C reads a `&cstr` up to its first zero byte, so it ends in one.
                let mut text = bytes.to_vec();
                text.push(0);
                Value::Register(self.global(mir::Global::Bytes(text.into())))
            }
            constant::Value::Aggregate(_) => unreachable!("an aggregate is kept in memory"),
        }
    }

    /// Writes a typed constant into its own storage; only its payload is shared.
    fn constant_into(
        &mut self,
        value: &constant::Value,
        ty: semantic_types::TypeId,
        place: mir::Place,
        span: Span,
    ) {
        match value {
            constant::Value::Aggregate(parts)
                if let Some(layout::Representation::Variants { .. }) =
                    self.types.representation(ty) =>
            {
                let (tag, payload_offset) = layout::enum_placed(self.types, ty);
                let [case, payload @ ..] = &parts[..] else {
                    unreachable!("an enum's constant starts with its tag")
                };
                self.constant_into(case, tag, place.clone(), span);
                if let [payload] = payload {
                    let constant::Value::Integer(case) = case else {
                        unreachable!("a tag is an integer")
                    };
                    let case = bigint::to_u64(64, false, case).expect("a tag fits 64 bits");
                    let payloads = self.types.payloads(ty).expect("an enum has payloads");
                    let payload_type = payloads[case as usize].expect("its case has a payload");
                    let at = place.then(mir::Step::Offset(payload_offset));
                    self.constant_into(payload, self.types.real(payload_type), at, span);
                }
            }
            constant::Value::Aggregate(parts) => {
                for (index, part) in parts.iter().enumerate() {
                    let (at, field_type) = self.field(place.clone(), ty, index);
                    self.constant_into(part, field_type, at, span);
                }
            }
            constant::Value::Bytes(bytes) if ty == semantic_types::TypeId::STR => {
                let address = self.global(mir::Global::Bytes(bytes.clone()));
                let length = mir::Operand::integer(self.usize, bytes.len() as u64);
                self.slice_words(address, length, place, span);
            }
            _ => {
                let value = self.constant(value, ty, span);
                self.put(place, value, ty, span);
            }
        }
    }

    /// The integer `value` of the type `integer` as an operand of its
    /// class: a type narrower than its class is extended to it, as every
    /// register of a narrow type holds its value (`narrow`).
    pub(super) fn integer_operand(
        &mut self,
        integer: semantic_types::Integer,
        value: &Limbs,
        span: Span,
    ) -> mir::Operand {
        let class = mir::Class::integer(integer.bits);
        let extended = bigint::extend(integer.bits, integer.signed, value, class.bits());
        self.class_constant(class, &extended, span)
    }

    /// The integer `value`, of `class`'s width, as an operand: a wide one is
    /// read-only data, loaded here, as a constant operand holds at most 128
    /// bits.
    pub(super) fn class_constant(
        &mut self,
        class: mir::Class,
        value: &Limbs,
        span: Span,
    ) -> mir::Operand {
        if let mir::Class::Wide(_) = class {
            let mut bytes = vec![0; class.bytes(self.types.target.pointer_bytes()) as usize];
            value.write_le_bytes(&mut bytes);
            let global = self.global(mir::Global::Bytes(bytes.into()));
            let place = mir::Place {
                root: mir::Root::At(global),
                steps: Box::default(),
            };
            return self.load(class, place, span);
        }
        let limbs = value.as_slice();
        mir::Operand::Constant {
            class,
            bits: [limbs[0], limbs.get(1).copied().unwrap_or(0)],
        }
    }

    /// The integer `value`, of one limb, of the type `integer` as an
    /// operand, cut to the type's width: `value` must fit it. A `usize` one
    /// is `Operand::integer(self.usize, value)`.
    pub(super) fn integer_constant(
        &mut self,
        integer: semantic_types::Integer,
        value: u64,
        span: Span,
    ) -> mir::Operand {
        self.integer_operand(integer, &Limbs::new(integer.bits, &[value]), span)
    }

    /// `value`, a register of the type `integer` after an operation that
    /// may carry into the bits above its width, cut back to its width: the
    /// bits above are made its sign bit's, or zero. Nothing for a type as
    /// wide as its class.
    pub(super) fn narrow(
        &mut self,
        value: mir::Operand,
        integer: semantic_types::Integer,
        span: Span,
    ) -> mir::Operand {
        let class = mir::Class::integer(integer.bits);
        let extra = class.bits() - integer.bits;
        if extra == 0 {
            return value;
        }
        if integer.signed {
            let count = mir::Operand::integer(class, u64::from(extra));
            let up = self.integer(mir::IntegerOp::ShiftLeft, class, value, count, span);
            self.integer(mir::IntegerOp::SignedShiftRight, class, up, count, span)
        } else {
            let ones = Limbs::new(integer.bits, &[u64::MAX, u64::MAX]);
            let mask = self.integer_operand(integer, &ones, span);
            self.integer(mir::IntegerOp::And, class, value, mask, span)
        }
    }

    /// `array.len`: a slice's length, read; an array's, its type's, after
    /// computing the array for the call in it.
    fn lower_length(&mut self, value: Id<thir::Expr>, span: Span) -> Option<Value> {
        let value_type = self.types.real(self.thir.exprs[value].ty);
        // The place, not the value: no element moves out, no large array is
        // copied, and a `&mut []` stays usable.
        let place = self.place_of(value, false)?;
        if !self.types[value_type].is_slice_shaped() {
            let semantic_types::Type::Array { length, .. } = &self.types[value_type] else {
                unreachable!("`.len` is the length of an array, slice or `&str`")
            };
            // A register, not a constant: the checker took this length as
            // known only when the program runs, after the call, so a
            // division, shift, step or count using it is checked then.
            let slot = mir::Place::whole(self.register_slot(self.usize, span));
            self.store(
                self.usize,
                slot.clone(),
                mir::Operand::integer(self.usize, length.laid_out_length()),
                span,
            );
            return Some(Value::Register(self.load(self.usize, slot, span)));
        }
        let length = self.second_word(place);
        Some(Value::Register(self.load(self.usize, length, span)))
    }

    /// The place `expression` names: a variable or a temporary, whose value
    /// is stored here, then each field, dereference and element from it
    /// (`s.start.x` is one place), each element's index computed here, in
    /// the order written; or, for a value not in a variable, the memory
    /// its value is computed into. A slice checked here before a later
    /// index's call is held only until this returns, so the caller takes
    /// the place before running more code, or lends it itself. Only a
    /// `read_projection` can materialize just the selected constant part.
    pub(super) fn place_of(
        &mut self,
        expression: Id<thir::Expr>,
        read_projection: bool,
    ) -> Option<mir::Place> {
        // From the last step: each one, or the index expression of an element.
        let mut steps = Vec::new();
        let mut outer = expression;
        let root = loop {
            match self.thir.exprs[outer].kind {
                thir::ExprKind::Field { value, index } => {
                    let ty = self.types.real(self.thir.exprs[value].ty);
                    let (offset, _) = layout::part_placed(self.types, ty, u64::from(index));
                    steps.push(Ok(mir::Step::Offset(offset)));
                    outer = value;
                }
                thir::ExprKind::Part { value, place } => {
                    let ty = self.types.real(self.thir.exprs[value].ty);
                    let (offset, _) = layout::part_placed(self.types, ty, place);
                    steps.push(Ok(mir::Step::Offset(offset)));
                    outer = value;
                }
                thir::ExprKind::Dereference(reference) => {
                    let shared = self.is_shared(reference);
                    steps.push(Ok(mir::Step::Through { shared }));
                    outer = reference;
                }
                thir::ExprKind::Index { array, .. } => {
                    steps.push(Err(outer));
                    // A slice's elements are behind its first word.
                    let array_type = self.types.real(self.thir.exprs[array].ty);
                    if self.types[array_type].is_slice_shaped() {
                        let shared = self.is_shared(array);
                        steps.push(Ok(mir::Step::Through { shared }));
                    }
                    outer = array;
                }
                thir::ExprKind::Variable(variable) => {
                    break mir::Place::whole(self.slot_of(variable));
                }
                thir::ExprKind::Temporary {
                    variable,
                    value,
                    kept_by,
                } => {
                    let span = self.thir.exprs.span(outer);
                    let ty = self.types.real(self.thir.exprs[value].ty);
                    let value = self.lower_expr(value)?;
                    let temporary = self.slot_of(variable);
                    self.put(mir::Place::whole(temporary), value, ty, span);
                    // A kept one is in `declared` with its variable (`declare`).
                    if kept_by.is_none() {
                        self.declared.push(temporary); // until its statement ends
                    }
                    break mir::Place::whole(temporary);
                }
                thir::ExprKind::Constant(constant::Value::Aggregate(_))
                    if read_projection
                        && let Some(value) = self
                            .thir
                            .constant_value(&self.thir.exprs[expression].kind, self.types) =>
                {
                    // Keep this a read: arithmetic and range checks only skip
                    // validation for immediates the checker already validated.
                    let span = self.thir.exprs.span(expression);
                    let ty = self.types.real(self.thir.exprs[expression].ty);
                    let place = mir::Place::whole(self.temporary(ty, span));
                    self.constant_into(value, ty, place.clone(), span);
                    return Some(place);
                }
                // A value not in a variable: computed into memory, or a
                // reference in a register, gone through.
                _ => match self.lower_expr(outer)? {
                    Value::Memory(place) => break place,
                    Value::Moving(..) => unreachable!("a variable's value is read in place"),
                    Value::Register(address) => {
                        let Some(Ok(mir::Step::Through { .. })) = steps.pop() else {
                            unreachable!("only a reference's value is a register here")
                        };
                        break mir::Place {
                            root: mir::Root::At(address),
                            steps: Box::default(),
                        };
                    }
                    Value::Nothing => unreachable!("a place has a value"),
                },
            }
        };
        // A slice checked before a later index's call stays lent until
        // the element is taken, so the call cannot change it meanwhile.
        let index_has_call = |step: &Result<mir::Step, Id<thir::Expr>>| match *step {
            Ok(_) => false,
            Err(indexing) => match self.thir.exprs[indexing].kind {
                thir::ExprKind::Index { index, .. } => self.thir.has_call(index),
                _ => unreachable!("an index step is an index"),
            },
        };
        let first_call = steps.iter().position(index_has_call);
        let mut held = Vec::new();
        let mut place = root;
        for (position, step) in steps.into_iter().enumerate().rev() {
            let step = match step {
                Ok(step) => step,
                Err(indexing) => {
                    let called_later = first_call.is_some_and(|first| first < position);
                    let (step, lent) = self.lower_index(indexing, &place, called_later)?;
                    held.extend(lent);
                    step
                }
            };
            place = place.then(step);
        }
        let span = self.thir.exprs.span(expression);
        for lent in held {
            self.emit(mir::InstructionKind::Hold(lent), span);
        }
        Some(place)
    }

    /// Whether `pointer`, a reference, slice or raw pointer, is a shared
    /// one (`mir::Step::Through`).
    pub(super) fn is_shared(&self, pointer: Id<thir::Expr>) -> bool {
        let ty = self.types.real(self.thir.exprs[pointer].ty);
        self.types[ty].borrows() == Some(false)
    }

    /// The element `indexing` (`thir::ExprKind::Index`) takes of the
    /// elements at `elements`: its index, computed here as a `usize`, after
    /// stopping the program when it is outside them. A constant index into
    /// an array is inside, as the checker made sure. A slice's length is
    /// read after its index is computed, as the element itself is; when
    /// `called_later`, the slice is also lent, shared, and the loan given
    /// for the caller to hold until the element is taken.
    fn lower_index(
        &mut self,
        indexing: Id<thir::Expr>,
        elements: &mir::Place,
        called_later: bool,
    ) -> Option<(mir::Step, Option<mir::Operand>)> {
        let span = self.thir.exprs.span(indexing);
        let thir::ExprKind::Index { array, index } = self.thir.exprs[indexing].kind else {
            unreachable!("the caller found an index")
        };
        let viewed = self.types.real(self.thir.exprs[array].ty);
        let mut lent = None;
        let (element, checked, count) = match &self.types[viewed] {
            semantic_types::Type::Array {
                element, length, ..
            } if let Some(at) = self.known_position(index) => {
                let at = mir::Operand::integer(self.usize, at);
                (*element, at, Some(length.laid_out_length()))
            }
            semantic_types::Type::Array {
                element, length, ..
            } => {
                let (element, length) = (*element, length.laid_out_length());
                let value = self.lower_expr(index)?.register();
                let message = messages::array_index_message(length);
                let index_type = self.types.real(self.thir.exprs[index].ty);
                let checked = self.checked_usize(
                    value,
                    index_type,
                    mir::Comparison::UnsignedLessOrEqual,
                    Length::Known(length),
                    &message,
                    span,
                );
                (element, checked, Some(length))
            }
            &semantic_types::Type::Slice { element, .. } => {
                let value = self.lower_expr(index)?.register();
                // The slice's words are the place before its elements' step.
                let slice = mir::Place {
                    root: elements.root,
                    steps: elements.steps[..elements.steps.len() - 1].into(),
                };
                if called_later {
                    lent = Some(self.lend_checked_slice(slice.clone(), span));
                }
                let length = self.second_word(slice);
                let read = self.load(self.usize, length, span);
                let index_type = self.types.real(self.thir.exprs[index].ty);
                let checked = self.checked_usize(
                    value,
                    index_type,
                    mir::Comparison::UnsignedLessOrEqual,
                    Length::Read(read),
                    messages::SLICE_INDEX_MESSAGE,
                    span,
                );
                (element, checked, None)
            }
            _ => unreachable!("the checker indexes only an array or a slice"),
        };
        let (size, _) = layout::layout(self.types, self.types.real(element));
        let step = mir::Step::Index {
            index: checked,
            size,
            count,
        };
        Some((step, lent))
    }

    /// The integer `position`, an index or a slice's end, when it is a
    /// constant: the checker took only those that fit a `usize`, and an
    /// index into an array only one inside it.
    pub(super) fn known_position(&self, position: Id<thir::Expr>) -> Option<u64> {
        let thir::ExprKind::Constant(constant::Value::Integer(value)) =
            &self.thir.exprs[position].kind
        else {
            return None;
        };
        let semantic_types::Type::Integer(integer) =
            self.types[self.types.real(self.thir.exprs[position].ty)]
        else {
            unreachable!("a position is an integer")
        };
        let known = bigint::to_u64(integer.bits, integer.signed, value);
        Some(known.expect("the checker took only constant positions that fit a `usize`"))
    }

    /// `value`, an integer of the type `ty`, as a `usize`, after stopping
    /// the program with `message` when it is negative or `length` compares
    /// with it as `outside` says (`UnsignedLessOrEqual` for an index,
    /// `UnsignedLess` for an end that may be the length), checked at
    /// `span`. One no wider than a `usize` is converted first, a negative
    /// one, extended, above any length; a wider one is compared in its own
    /// type before it is cut to one.
    pub(super) fn checked_usize(
        &mut self,
        value: mir::Operand,
        ty: semantic_types::TypeId,
        outside: mir::Comparison,
        length: Length,
        message: &str,
        span: Span,
    ) -> mir::Operand {
        let (&semantic_types::Type::Integer(integer), &semantic_types::Type::Integer(size)) =
            (&self.types[ty], &self.types[self.types.usize])
        else {
            unreachable!("a position and `usize` are integers")
        };
        let wide = integer.bits > size.bits;
        if wide && integer.signed {
            let zero = self.integer_constant(integer, 0, span);
            let class = mir::Class::integer(integer.bits);
            let failed = self.compare(mir::Comparison::SignedLess, class, value, zero, span);
            self.emit_check(failed, message, span);
        }
        let compared = if wide || ty == self.types.usize {
            value
        } else {
            self.convert_integer(value, integer, size, span)
        };
        let compared_type = if wide { integer } else { size };
        let compared_class = mir::Class::integer(compared_type.bits);
        let limit = match length {
            Length::Known(length) => self.integer_constant(compared_type, length, span),
            Length::Read(length) if wide => self.convert_integer(length, size, integer, span),
            Length::Read(length) => length,
        };
        // The comparison is unsigned: a negative value, extended, is above
        // any length, and a wide signed one was refused above.
        let failed = self.compare(outside, compared_class, limit, compared, span);
        self.emit_check(failed, message, span);
        if wide {
            self.convert_integer(value, integer, size, span)
        } else {
            compared
        }
    }

    pub(super) fn convert_integer(
        &mut self,
        value: mir::Operand,
        from: semantic_types::Integer,
        to: semantic_types::Integer,
        span: Span,
    ) -> mir::Operand {
        let (from_class, to_class) = (mir::Class::integer(from.bits), mir::Class::integer(to.bits));
        let converted = if from_class == to_class {
            value
        } else {
            let cast = from.cast_to(to);
            self.convert(cast, from_class, to_class, value, span)
        };
        // To a type narrower than its class, or one read with the other sign.
        if to.bits < from.bits || to.bits < to_class.bits() && from.signed != to.signed {
            self.narrow(converted, to, span)
        } else {
            converted
        }
    }

    pub(super) fn binary(
        &mut self,
        op: operators::BinaryOp,
        left_type: semantic_types::TypeId,
        right_type: semantic_types::TypeId,
        left_value: mir::Operand,
        right_value: mir::Operand,
        span: Span,
    ) -> mir::Operand {
        let right_constant = matches!(right_value, mir::Operand::Constant { .. });
        let number = &self.types[left_type];
        match *number {
            semantic_types::Type::Integer(_) | semantic_types::Type::Float(_) => {
                let Some(class) = self.class(left_type) else {
                    unreachable!("a number is a register")
                };
                match arithmetic::binary_operation(op, number) {
                    arithmetic::BinaryOperation::Compare {
                        comparison,
                        swapped,
                    } => {
                        let (left, right) = if swapped {
                            (right_value, left_value)
                        } else {
                            (left_value, right_value)
                        };
                        self.compare(comparison, class, left, right, span)
                    }
                    arithmetic::BinaryOperation::Float(operation) => {
                        let kind = mir::InstructionKind::Float {
                            operation,
                            class,
                            left: left_value,
                            right: right_value,
                        };
                        self.emit(kind, span)
                    }
                    arithmetic::BinaryOperation::Integer(operation) => {
                        let semantic_types::Type::Integer(integer) = *number else {
                            unreachable!("an integer operation is on integers")
                        };
                        let right = match operation {
                            mir::IntegerOp::SignedDivide
                            | mir::IntegerOp::UnsignedDivide
                            | mir::IntegerOp::SignedRemainder
                            | mir::IntegerOp::UnsignedRemainder => {
                                if !right_constant {
                                    let zero = Limbs::new(class.bits(), &[]);
                                    let zero = self.class_constant(class, &zero, span);
                                    let failed = self.compare(
                                        mir::Comparison::Equal,
                                        class,
                                        right_value,
                                        zero,
                                        span,
                                    );
                                    self.emit_check(failed, messages::DIVISION_BY_ZERO, span);
                                }
                                right_value
                            }
                            mir::IntegerOp::ShiftLeft
                            | mir::IntegerOp::SignedShiftRight
                            | mir::IntegerOp::UnsignedShiftRight => {
                                let semantic_types::Type::Integer(count_type) =
                                    self.types[right_type]
                                else {
                                    unreachable!("a shift count is an integer")
                                };
                                self.shift_count(
                                    right_value,
                                    count_type,
                                    integer,
                                    right_constant,
                                    span,
                                )
                            }
                            _ => right_value,
                        };
                        self.arithmetic(operation, integer, left_value, right, span)
                    }
                }
            }
            semantic_types::Type::Bool => {
                let class = mir::Class::I8;
                match op {
                    operators::BinaryOp::EqualTo => {
                        self.compare(mir::Comparison::Equal, class, left_value, right_value, span)
                    }
                    operators::BinaryOp::NotEqualTo => self.compare(
                        mir::Comparison::NotEqual,
                        class,
                        left_value,
                        right_value,
                        span,
                    ),
                    _ => unreachable!("the checker allows no other `bool` operator"),
                }
            }
            semantic_types::Type::RawPointer { .. }
            | semantic_types::Type::CString
            | semantic_types::Type::Reference { .. } => match op {
                // `rawptr + usize`: the address that many bytes on.
                operators::BinaryOp::Add => self.integer(
                    mir::IntegerOp::Add,
                    mir::Class::Pointer,
                    left_value,
                    right_value,
                    span,
                ),
                operators::BinaryOp::EqualTo => self.compare(
                    mir::Comparison::Equal,
                    mir::Class::Pointer,
                    left_value,
                    right_value,
                    span,
                ),
                operators::BinaryOp::NotEqualTo => self.compare(
                    mir::Comparison::NotEqual,
                    mir::Class::Pointer,
                    left_value,
                    right_value,
                    span,
                ),
                _ => unreachable!("the checker allows no other pointer operator"),
            },
            _ => unreachable!("the checker allows operators on numbers, `bool`s and pointers"),
        }
    }

    /// The count of a shift of a value of the type `shifted`, `count` of
    /// the type `count_type`, as the shifted type's class, after stopping
    /// the program when it is below 0 or not below the width: read
    /// unsigned, a negative count is above any width. A constant count the
    /// checker already refused when outside.
    fn shift_count(
        &mut self,
        count: mir::Operand,
        count_type: semantic_types::Integer,
        shifted: semantic_types::Integer,
        constant: bool,
        span: Span,
    ) -> mir::Operand {
        let count_class = mir::Class::integer(count_type.bits);
        if !constant {
            // The bits a count needs to reach the width, besides a sign bit.
            let width_bits = u32::BITS - shifted.bits.leading_zeros();
            let failed = if count_type.bits - u32::from(count_type.signed) >= width_bits {
                let width = self.integer_constant(count_type, u64::from(shifted.bits), span);
                let failed = mir::Comparison::UnsignedLessOrEqual;
                Some(self.compare(failed, count_class, width, count, span))
            } else if count_type.signed {
                // No count of its type reaches the width: only a negative
                // one is outside.
                let zero = self.integer_constant(count_type, 0, span);
                Some(self.compare(mir::Comparison::SignedLess, count_class, count, zero, span))
            } else {
                None // an unsigned count too narrow to reach the width
            };
            if let Some(failed) = failed {
                self.emit_check(failed, &messages::shift_count_message(shifted.bits), span);
            }
        }
        let shifted_class = mir::Class::integer(shifted.bits);
        if count_class == shifted_class {
            return count;
        }
        // Inside the width, so it fits any class.
        if let mir::Operand::Constant { bits, .. } = count {
            let count = Limbs::new(shifted.bits, &bits);
            return self.integer_operand(shifted, &count, span);
        }
        let cast = if count_class.bits() > shifted_class.bits() {
            mir::Cast::Truncate
        } else {
            mir::Cast::ZeroExtend
        };
        self.convert(cast, count_class, shifted_class, count, span)
    }

    fn lower_unary(
        &mut self,
        op: operators::UnaryOp,
        value: Id<thir::Expr>,
        ty: semantic_types::TypeId,
        span: Span,
    ) -> Option<Value> {
        let operand = self.lower_expr(value)?.register();
        let result = match (op, &self.types[ty]) {
            (operators::UnaryOp::Negate, &semantic_types::Type::Integer(integer)) => {
                let zero = self.integer_constant(integer, 0, span);
                self.arithmetic(mir::IntegerOp::Subtract, integer, zero, operand, span)
            }
            (operators::UnaryOp::Negate, &semantic_types::Type::Float(float)) => {
                let class = float.class();
                // From -0.0, so that -(0.0) is -0.0 and -(-0.0) is 0.0.
                let sign = if float == semantic_types::Float::F32 {
                    1 << 31
                } else {
                    1 << 63
                };
                let zero = mir::Operand::integer(class, sign);
                let kind = mir::InstructionKind::Float {
                    operation: mir::FloatOp::Subtract,
                    class,
                    left: zero,
                    right: operand,
                };
                self.emit(kind, span)
            }
            // All ones of the type, extended as its values are, so the bits
            // above the width flip to what they should be.
            (operators::UnaryOp::BitNot, &semantic_types::Type::Integer(integer)) => {
                let class = mir::Class::integer(integer.bits);
                let ones = vec![u64::MAX; integer.bits.div_ceil(64) as usize];
                let ones = Limbs::new(integer.bits, &ones);
                let ones = self.integer_operand(integer, &ones, span);
                self.integer(mir::IntegerOp::Xor, class, operand, ones, span)
            }
            (operators::UnaryOp::LogicalNot, semantic_types::Type::Bool) => {
                let zero = mir::Operand::integer(mir::Class::I8, 0);
                self.compare(mir::Comparison::Equal, mir::Class::I8, operand, zero, span)
            }
            _ => unreachable!("the checker allows no other unary operator"),
        };
        Some(Value::Register(result))
    }

    /// The number, `bool` or raw pointer `value` converted to the type `to`.
    fn lower_convert(
        &mut self,
        value: Id<thir::Expr>,
        to: semantic_types::TypeId,
        span: Span,
    ) -> Option<Value> {
        let from = self.types.real(self.thir.exprs[value].ty);
        let operand = self.lower_expr(value)?.register();
        let converted = match (&self.types[from], &self.types[to]) {
            (&semantic_types::Type::Integer(from), &semantic_types::Type::Integer(to)) => {
                self.convert_integer(operand, from, to, span)
            }
            (semantic_types::Type::Bool, &semantic_types::Type::Integer(to)) => {
                self.convert_integer(operand, semantic_types::Integer::BOOL, to, span)
            }
            _ => {
                let (semantic_types::Conversion::Implicit(cast)
                | semantic_types::Conversion::NeedsCast(cast)) = self.types.conversion(from, to)
                else {
                    unreachable!("check converts only a pair that converts")
                };
                let class = |ty| self.class(ty).expect("a converted value is a register");
                self.convert(cast, class(from), class(to), operand, span)
            }
        };
        Some(Value::Register(converted))
    }

    pub(super) fn convert(
        &mut self,
        cast: mir::Cast,
        from: mir::Class,
        to: mir::Class,
        value: mir::Operand,
        span: Span,
    ) -> mir::Operand {
        let kind = mir::InstructionKind::Convert {
            cast,
            from,
            to,
            value,
        };
        self.emit(kind, span)
    }

    /// Puts the value of `expression` at `place`, a place nothing the
    /// expression reads can see: a new variable, an argument's copy, the
    /// result, or a field of one of them. A literal, or a call giving its
    /// value in memory, is built right there, with no copy; an assignment's
    /// target may be read by its value, so it is not such a place.
    pub(super) fn lower_into(
        &mut self,
        expression: Id<thir::Expr>,
        place: mir::Place,
    ) -> Option<()> {
        // Literals nest as deep as the source.
        source::grow_stack(|| {
            let span = self.thir.exprs.span(expression);
            let thir::Expr { ty, kind } = &self.thir.exprs[expression];
            let ty = self.types.real(*ty);
            match kind {
                _ if ty == semantic_types::TypeId::INVALID => None,
                thir::ExprKind::RecordLiteral(fields) => {
                    self.lower_struct_literal(*fields, ty, place)
                }
                thir::ExprKind::Variant { case, payload } => {
                    let (tag, payload_offset) = layout::enum_placed(self.types, ty);
                    let class = self.class(tag).expect("a tag is an integer");
                    let case = mir::Operand::integer(class, u64::from(*case));
                    self.store(class, place.clone(), case, span);
                    match payload {
                        Some(payload) => {
                            let at = place.then(mir::Step::Offset(payload_offset));
                            self.lower_into(*payload, at)
                        }
                        None => Some(()),
                    }
                }
                thir::ExprKind::Constant(value) => {
                    self.constant_into(value, ty, place, span);
                    Some(())
                }
                thir::ExprKind::ToInterface {
                    reference,
                    implementation,
                } => {
                    let reference = self.lower_expr(*reference)?.register();
                    self.lower_to_interface(reference, *implementation, ty, place, span);
                    Some(())
                }
                thir::ExprKind::Borrow(borrowed) if self.class(ty).is_none() => {
                    self.lower_borrow(*borrowed, ty, place, span)
                }
                thir::ExprKind::Slice { .. } => self.lower_slice(expression, place),
                thir::ExprKind::Range { .. } => self.lower_range(expression, place),
                thir::ExprKind::ArrayLiteral(parts) => {
                    self.lower_array_literal(*parts, ty, place, span)
                }
                thir::ExprKind::Call {
                    callee,
                    signature,
                    arguments,
                } if matches!(self.result_passing(ty), Some(mir::Passing::Memory { .. })) => {
                    let destination = Some(place);
                    self.lower_call(*callee, *signature, *arguments, ty, destination, span)?;
                    Some(())
                }
                _ => {
                    let value = self.lower_expr(expression)?;
                    self.put(place, value, ty, span);
                    Some(())
                }
            }
        })
    }

    /// A call of `callee`, of the function type `signature`, with
    /// `arguments`, giving a value of the type `ty`. An argument kept in
    /// memory is passed as the address of a private copy, which the callee
    /// may change; a result kept in memory is written where a hidden first
    /// argument points: at `destination` when given (`lower_into`), else in
    /// a new temporary.
    fn lower_call(
        &mut self,
        callee: model::Callee,
        signature: semantic_types::TypeId,
        arguments: arena::List<thir::Expr>,
        ty: semantic_types::TypeId,
        destination: Option<mir::Place>,
        span: Span,
    ) -> Option<Value> {
        let semantic_types::Type::Function { origins, .. } =
            &self.types[self.types.real(signature)]
        else {
            unreachable!("a call's signature is a function type")
        };
        let mut passed = Vec::with_capacity(arguments.len());
        let mut parameters = Vec::with_capacity(arguments.len());
        let c_symbol = match callee {
            model::Callee::Function(function) => {
                model::program::c_symbol(self.modules, function.definition)
            }
            model::Callee::Method(_) => None,
        };
        let result = self.result_passing(ty);
        let result_place = match result {
            Some(mir::Passing::Memory { size, .. }) => {
                let place =
                    destination.unwrap_or_else(|| mir::Place::whole(self.temporary(ty, span)));
                Some((place, size))
            }
            _ => None,
        };
        // Each argument is passed as it is when lowered, before the next
        // one runs: a value in memory is copied then.
        let mut pending = self.thir.children.lists.items(arguments);
        let callee = match callee {
            model::Callee::Function(function) => mir::Callee::Function(function),
            // The receiver, the first argument, is an interface value: its
            // address is passed, and its table holds the method at `slot`.
            model::Callee::Method(slot) => {
                let receiver = pending.next().expect("a method call has its receiver");
                let receiver_type = self.types.real(self.thir.exprs[receiver].ty);
                // An owned interface taken by value moves once its words
                // are read.
                let (view, moved_at) = match self.lower_expr(receiver)? {
                    Value::Moving(place, read) => (place, Some(read)),
                    value => (value.memory(), None),
                };
                let address = self.load(mir::Class::Pointer, view.clone(), span);
                let table_place = self.second_word(view.clone());
                let table = self.load(mir::Class::Pointer, table_place, span);
                if let Some(read) = moved_at {
                    self.mark_moved(view, receiver_type, read);
                }
                let method_place = mir::Place {
                    root: mir::Root::At(table),
                    steps: Box::new([mir::Step::Offset(
                        u64::from(slot) * self.types.target.pointer_bytes(),
                    )]),
                };
                let method = self.load(mir::Class::Pointer, method_place, span);
                passed.push(address);
                parameters.push(mir::Passing::Register {
                    class: mir::Class::Pointer,
                    signed: false,
                });
                mir::Callee::Pointer(method)
            }
        };
        for argument in pending {
            let argument_type = self.types.real(self.thir.exprs[argument].ty);
            // An argument to a parameter whose type has an error, reported
            // where it was written, which may be another module.
            if argument_type == semantic_types::TypeId::INVALID {
                return None;
            }
            let passing = self.passing(argument_type);
            parameters.push(passing);
            match passing {
                mir::Passing::Register { .. } => passed.push(self.lower_expr(argument)?.register()),
                mir::Passing::Memory { size, .. } => {
                    let copy = self.temporary(argument_type, span);
                    self.lower_into(argument, mir::Place::whole(copy))?;
                    let kind = mir::InstructionKind::Address {
                        place: mir::Place::whole(copy),
                        size,
                    };
                    passed.push(self.emit(kind, span));
                }
            }
        }
        let c_function = c_symbol.is_some();
        let c = c_symbol.map(|symbol| {
            let argument_types = (self.thir.children.lists.items(arguments))
                .map(|argument| self.types.real(self.thir.exprs[argument].ty));
            c_abi::c_signature(self.types, symbol, ty, argument_types)
        });
        self.mir.signatures.push(mir::Signature {
            parameters: parameters.into(),
            result,
            c,
            origins: origins.clone(),
        });
        let kind = mir::InstructionKind::Call {
            callee,
            signature: (self.mir.signatures.len() - 1) as u32,
            arguments: passed.into(),
            result: result_place.clone(),
        };
        let mut called = self.emit(kind, span);
        // C leaves the bits of a register above a narrow integer unset.
        if let (true, &semantic_types::Type::Integer(integer)) =
            (c_function, &self.types[self.types.real(ty)])
        {
            called = self.narrow(called, integer, span);
        }
        Some(match (result, result_place) {
            (Some(mir::Passing::Register { .. }), _) => Value::Register(called),
            (Some(mir::Passing::Memory { .. }), Some((place, _))) => Value::Memory(place),
            _ => Value::Nothing,
        })
    }

    /// The interface value of the type `ty` viewing what `reference`
    /// points at, with the table of `implementation`: its two words at
    /// `place`.
    fn lower_to_interface(
        &mut self,
        reference: mir::Operand,
        implementation: semantic_types::ImplementationId,
        ty: semantic_types::TypeId,
        place: mir::Place,
        span: Span,
    ) {
        let methods = self.types.implementation(implementation);
        let interface = match self.types[ty] {
            semantic_types::Type::InterfaceReference { interface, .. } => interface,
            _ => ty, // an owned interface
        };
        let semantic_types::Type::Interface {
            methods: signatures,
            ..
        } = &self.types[interface]
        else {
            unreachable!("an interface reference's interface is checked")
        };
        // In the interface's method types `self` is `&Shape` or an owned
        // `Shape`; both pass an address, as a call through the table does.
        let table = (methods.iter().zip(signatures))
            .map(|(&copy, &signature)| (copy, self.signature(signature)))
            .collect();
        let table = self.global(mir::Global::Functions(table));
        self.interface_words(reference, table, place, span);
    }

    /// `&borrowed` or `&mut borrowed` as the slice or interface reference
    /// type `ty`, at `to`: a loan of the place, and for a slice its two
    /// words, for an interface reference the value's address and table. A
    /// reference is one register (`lower_expr`).
    fn lower_borrow(
        &mut self,
        borrowed: Id<thir::Expr>,
        ty: semantic_types::TypeId,
        to: mir::Place,
        span: Span,
    ) -> Option<()> {
        let Some(mutable) = self.types[ty].borrows() else {
            unreachable!("a borrow's type is a reference, slice or interface reference")
        };
        let place = self.place_of(borrowed, false)?;
        let borrowed_type = self.types.real(self.thir.exprs[borrowed].ty);
        match (&self.types[borrowed_type], &self.types[ty]) {
            // A slice of an array's elements, or a slice's elements lent again.
            (_, semantic_types::Type::Slice { .. }) => {
                let (elements, size, length) = if let semantic_types::Type::Array {
                    length, ..
                } = &self.types[borrowed_type]
                {
                    let (size, _) = layout::layout(self.types, borrowed_type);
                    let length = mir::Operand::integer(self.usize, length.laid_out_length());
                    (place, Some(size), length)
                } else {
                    let length = self.second_word(place.clone());
                    let length = self.load(self.usize, length, span);
                    let shared = self.is_shared(borrowed);
                    (place.then(mir::Step::Through { shared }), None, length)
                };
                let address = self.borrow(elements, size, mutable, &mir::SLICE_WORDS, span);
                self.slice_words(address, length, to, span);
            }
            // An interface's value lent again as an interface reference, under a
            // new loan: what an interface reference views (the place ends by
            // going through it, so its two words are before that), or what an
            // owned interface took (behind its own two words).
            (
                semantic_types::Type::Interface { .. },
                semantic_types::Type::InterfaceReference { .. },
            ) => {
                let (words, viewed) = match place.steps.last() {
                    Some(mir::Step::Through { .. }) => (
                        mir::Place {
                            root: place.root,
                            steps: place.steps[..place.steps.len() - 1].into(),
                        },
                        place,
                    ),
                    _ => (
                        place.clone(),
                        place.then(mir::Step::Through { shared: false }),
                    ),
                };
                // Only the program knows which type's value it views.
                let address = self.borrow(viewed, None, mutable, &mir::REFERENCE_WORDS, span);
                let table_place = self.second_word(words);
                let table = self.load(mir::Class::Pointer, table_place, span);
                self.interface_words(address, table, to, span);
            }
            _ => unreachable!("a reference is one register"),
        }
        Some(())
    }

    /// A loan of `size` bytes from `place` (`None`: all there are),
    /// named by `words` in messages: its address.
    pub(super) fn borrow(
        &mut self,
        place: mir::Place,
        size: Option<u64>,
        mutable: bool,
        words: &'static mir::LoanWords,
        span: Span,
    ) -> mir::Operand {
        let kind = mir::InstructionKind::Borrow {
            place,
            size,
            mutable,
            words,
        };
        self.emit(kind, span)
    }

    /// A shared loan of the two words of the slice at `slice`, whose length
    /// is checked before a call: its `Hold` after the call keeps the call
    /// from changing the slice before the checked part is taken.
    pub(super) fn lend_checked_slice(&mut self, slice: mir::Place, span: Span) -> mir::Operand {
        let words = Some(2 * self.types.target.pointer_bytes());
        self.borrow(slice, words, false, &mir::REFERENCE_WORDS, span)
    }

    /// An interface reference or owned interface at `place`: `address` and
    /// its methods' `table` as its two words.
    fn interface_words(
        &mut self,
        address: mir::Operand,
        table: mir::Operand,
        place: mir::Place,
        span: Span,
    ) {
        self.store_reference(place.clone(), address, span);
        let table_place = self.second_word(place);
        self.store(mir::Class::Pointer, table_place, table, span);
    }

    /// A slice value at `place`: `address` and `length` as its two words.
    pub(super) fn slice_words(
        &mut self,
        address: mir::Operand,
        length: mir::Operand,
        place: mir::Place,
        span: Span,
    ) {
        self.store_reference(place.clone(), address, span);
        let length_place = self.second_word(place);
        self.store(self.usize, length_place, length, span);
    }

    /// `value orelse fallback`, of the type `ty`: `holds`, then `value` when
    /// it is true, or else `fallback`, run only then.
    fn lower_or_else(
        &mut self,
        holds: Id<thir::Expr>,
        value: Id<thir::Expr>,
        fallback: Id<thir::Expr>,
        ty: semantic_types::TypeId,
        span: Span,
    ) -> Option<Value> {
        let (holds_span, value_span, fallback_span) = (
            self.thir.exprs.span(holds),
            self.thir.exprs.span(value),
            self.thir.exprs.span(fallback),
        );
        // What `holds` stores in its temporary, `value` reads again.
        let holds = self.lower_expr(holds)?.register();
        let result = mir::Place::whole(self.temporary(ty, span));
        let held_block = self.new_block(value_span);
        let fallback_block = self.new_block(fallback_span);
        let join = self.new_block(span);
        self.finish(mir::Terminator::Branch {
            condition: holds,
            span: holds_span,
            then: held_block,
            otherwise: fallback_block,
        });
        self.block = held_block;
        let held = self.lower_expr(value)?;
        self.put(result.clone(), held, ty, value_span);
        self.finish(mir::Terminator::Jump(join));
        self.block = fallback_block;
        // The fallback's temporaries end with it, as it may not run.
        let temporaries = self.declared.len();
        let fallback = self.lower_expr(fallback)?;
        // A block that leaves gives nothing.
        if !matches!(fallback, Value::Nothing) {
            self.put(result.clone(), fallback, ty, fallback_span);
        }
        self.close_scopes(temporaries, fallback_span);
        self.finish(mir::Terminator::Jump(join));
        self.block = join;
        Some(self.read(result, ty, span))
    }

    /// `left == right`, or `!=` as `op` says, of a type kept in memory,
    /// compared part by part (`equal_at`). `left` is set aside before
    /// `right` runs, which may change it, as a register is read before the
    /// right operand runs: a value `==` compares holds no loan. A variable
    /// or a constant runs nothing that could change it.
    fn lower_equal_in_memory(
        &mut self,
        op: operators::BinaryOp,
        left: Id<thir::Expr>,
        right: Id<thir::Expr>,
        span: Span,
    ) -> Option<Value> {
        let ty = self.types.real(self.thir.exprs[left].ty);
        let left_span = self.thir.exprs.span(left);
        let left = self.lower_expr(left)?;
        let mut left = self.in_memory(left, ty, left_span);
        let right_runs_nothing = matches!(
            self.thir.exprs[right].kind,
            thir::ExprKind::Variable(_) | thir::ExprKind::Constant(_)
        );
        if !right_runs_nothing && !self.in_temporary_slot(&left) {
            let slot = self.temporary(ty, left_span);
            let (size, _) = layout::layout(self.types, ty);
            let to = mir::Place::whole(slot);
            let copy = mir::InstructionKind::Copy {
                to: to.clone(),
                from: left,
                size,
                holds_loans: false,
            };
            self.emit(copy, left_span);
            left = to;
        }
        let right = self.lower_expr(right)?;
        let right = self.in_memory(right, ty, span);
        let equal = self.equal_at(ty, left, right, span);
        if op == operators::BinaryOp::EqualTo {
            return Some(Value::Register(equal));
        }
        let no = mir::Operand::integer(mir::Class::I8, 0);
        let differ = self.compare(mir::Comparison::Equal, mir::Class::I8, equal, no, span);
        Some(Value::Register(differ))
    }

    /// `value` as a place: a reference arrives in a register, so it is
    /// stored in a temporary slot to be compared through.
    fn in_memory(&mut self, value: Value, ty: semantic_types::TypeId, span: Span) -> mir::Place {
        let Value::Register(_) = value else {
            return value.memory();
        };
        let slot = self.temporary(ty, span);
        self.put(mir::Place::whole(slot), value, ty, span);
        mir::Place::whole(slot)
    }

    /// Whether the values of the type `ty` at `left` and `right` are equal,
    /// as `==` compares them (`uncompared_part`): a value compared as held
    /// (`Type::compares_held`) by its operation; an optional by its case, then, when both hold one, by
    /// what they hold, so a `none`'s memory is never read; a reference by
    /// what it points to; a tuple's parts and an array's elements each, all
    /// of them.
    fn equal_at(
        &mut self,
        ty: semantic_types::TypeId,
        left: mir::Place,
        right: mir::Place,
        span: Span,
    ) -> mir::Operand {
        let ty = self.types.real(ty);
        if self.types[ty].compares_held() {
            let class = self
                .class(ty)
                .expect("a value `==` compares as held is a register");
            let left = self.load(class, left, span);
            let right = self.load(class, right, span);
            return self.binary(operators::BinaryOp::EqualTo, ty, ty, left, right, span);
        }
        let flag = mir::Class::I8;
        let types = self.types;
        match &types[ty] {
            &semantic_types::Type::Reference { target, mutable } => {
                let step = mir::Step::Through { shared: !mutable };
                self.equal_at(target, left.then(step), right.then(step), span)
            }
            semantic_types::Type::Tuple { parts } => {
                let mut equal = mir::Operand::integer(flag, 1);
                for index in 0..parts.len() {
                    let (offset, part) = layout::part_placed(self.types, ty, index as u64);
                    let step = mir::Step::Offset(offset);
                    let (left, right) = (left.clone().then(step), right.clone().then(step));
                    let part_equal = self.equal_at(part, left, right, span);
                    equal = self.integer(mir::IntegerOp::And, flag, equal, part_equal, span);
                }
                equal
            }
            &semantic_types::Type::Array { element, .. } => {
                let Some((_, Some(count))) = types[ty].elements() else {
                    unreachable!("a lowered array's length is known")
                };
                let (size, _) = layout::layout(self.types, element);
                let result = self.register_slot(flag, span);
                let all = mir::Operand::integer(flag, 1);
                self.store(flag, mir::Place::whole(result), all, span);
                let elements = mir::Operand::integer(self.usize, count);
                self.for_each_index(elements, span, |lowering, at| {
                    let step = mir::Step::Index {
                        index: at,
                        size,
                        count: Some(count),
                    };
                    let (left, right) = (left.clone().then(step), right.clone().then(step));
                    let equal = lowering.equal_at(element, left, right, span);
                    let so_far = lowering.load(flag, mir::Place::whole(result), span);
                    let both = lowering.integer(mir::IntegerOp::And, flag, so_far, equal, span);
                    lowering.store(flag, mir::Place::whole(result), both, span);
                });
                self.load(flag, mir::Place::whole(result), span)
            }
            &semantic_types::Type::Optional { value } => {
                let (tag, payload_offset) = layout::enum_placed(self.types, ty);
                let class = self.class(tag).expect("a tag is an integer");
                let left_case = self.load(class, left.clone(), span);
                let right_case = self.load(class, right.clone(), span);
                let same = self.compare(mir::Comparison::Equal, class, left_case, right_case, span);
                let result = self.register_slot(flag, span);
                self.store(flag, mir::Place::whole(result), same, span);
                let holds = u64::from(layout::OPTIONAL_HOLDS);
                let holds = mir::Operand::integer(class, holds);
                let holds = self.compare(mir::Comparison::Equal, class, left_case, holds, span);
                let both_hold = self.integer(mir::IntegerOp::And, flag, same, holds, span);
                let [held, join] = [(); 2].map(|()| self.new_block(span));
                self.finish(mir::Terminator::Branch {
                    condition: both_hold,
                    span,
                    then: held,
                    otherwise: join,
                });
                self.block = held;
                let step = mir::Step::Offset(payload_offset);
                let (left, right) = (left.then(step), right.then(step));
                let equal = self.equal_at(value, left, right, span);
                self.store(flag, mir::Place::whole(result), equal, span);
                self.finish(mir::Terminator::Jump(join));
                self.block = join;
                self.load(flag, mir::Place::whole(result), span)
            }
            _ => unreachable!("`==` takes no other type (`uncompared_part`)"),
        }
    }

    /// `left && right` or `left || right`: `right` runs only when `left`
    /// does not decide the result, and a hidden byte holds the result where
    /// both meet.
    fn lower_short_circuit(
        &mut self,
        op: operators::BinaryOp,
        left: Id<thir::Expr>,
        right: Id<thir::Expr>,
        span: Span,
    ) -> Option<Value> {
        let (left_span, right_span) = (self.thir.exprs.span(left), self.thir.exprs.span(right));
        let result = self.register_slot(mir::Class::I8, span);
        // Each side's temporaries end with it: a `bool` holds no reference,
        // and `right` may not run.
        let temporaries = self.declared.len();
        let left = self.lower_expr(left)?.register();
        self.close_scopes(temporaries, left_span);
        // When `left` decides, `&&` is false and `||` is true.
        let decided = mir::Operand::integer(
            mir::Class::I8,
            u64::from(op == operators::BinaryOp::LogicalOr),
        );
        self.store(mir::Class::I8, mir::Place::whole(result), decided, span);
        let right_block = self.new_block(right_span);
        let join = self.new_block(span);
        let (then, otherwise) = match op {
            operators::BinaryOp::LogicalAnd => (right_block, join),
            _ => (join, right_block),
        };
        self.finish(mir::Terminator::Branch {
            condition: left,
            span: left_span,
            then,
            otherwise,
        });
        self.block = right_block;
        let right = self.lower_expr(right)?.register();
        self.store(mir::Class::I8, mir::Place::whole(result), right, span);
        self.close_scopes(temporaries, right_span);
        self.finish(mir::Terminator::Jump(join));
        self.block = join;
        Some(Value::Register(self.load(
            mir::Class::I8,
            mir::Place::whole(result),
            span,
        )))
    }
}

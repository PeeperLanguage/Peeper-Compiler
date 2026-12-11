//! Lowering `==` and `!=` on values compared by what they hold: tuples,
//! arrays, optionals, references, slices, `&str` and `&cstr`, part by part,
//! with the loops and branches that needs (`uncompared_part` in the checker
//! decides what compares).

use arena::Id;
use model::layout;
use model::semantic_types;
use model::thir;
use source::Span;
use tree::operators;

use crate::Lowering;
use crate::Value;

impl Lowering<'_> {
    /// `left == right`, or `!=` as `op` says, of a type compared by what it
    /// holds, part by part (`equal_at`). `left` is set aside before
    /// `right` runs, which may change it, as a register is read before the
    /// right operand runs: a value `==` compares holds no loan. A variable
    /// or a constant runs nothing that could change it.
    pub(super) fn lower_equal_in_memory(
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
    /// stored in a temporary slot to be compared through. A value whose type
    /// moves is only read: `==` takes nothing from it.
    fn in_memory(&mut self, value: Value, ty: semantic_types::TypeId, span: Span) -> mir::Place {
        match value {
            Value::Register(_) => {
                let slot = self.temporary(ty, span);
                self.put(mir::Place::whole(slot), value, ty, span);
                mir::Place::whole(slot)
            }
            Value::Moving(place, _) => place,
            Value::Memory(_) | Value::Nothing => value.memory(),
        }
    }

    /// Whether the values of the type `ty` at `left` and `right` are equal,
    /// as `==` compares them (`uncompared_part`): a value compared as held
    /// (`Type::compares_held`) by its operation; an optional by its case,
    /// then, when both hold one, by what they hold, so a `none`'s memory is
    /// never read; a reference by what it points to; a tuple's parts and an
    /// array's elements each, all of them; a slice or `&str` by length, then
    /// by each element, never reading one when the lengths differ; a `&cstr`
    /// by its bytes up to the terminating zero.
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
                let result = self.register_slot(flag, span);
                let all = mir::Operand::integer(flag, 1);
                self.store(flag, mir::Place::whole(result), all, span);
                let elements = mir::Operand::integer(self.usize, count);
                self.and_each_element(
                    element,
                    (left, right),
                    (elements, Some(count)),
                    result,
                    span,
                );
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
            &semantic_types::Type::Slice { element, mutable } => {
                self.equal_slices(element, !mutable, (left, right), span)
            }
            semantic_types::Type::Str => {
                self.equal_slices(semantic_types::TypeId::U8, true, (left, right), span)
            }
            semantic_types::Type::CString => self.equal_c_strings(left, right, span),
            _ => unreachable!("`==` takes no other type (`uncompared_part`)"),
        }
    }

    /// Whether the slices or texts at `left` and `right`, both of
    /// `element`s behind their address, `shared` as `mir::Step::Through`
    /// says, are equal: the lengths first, then, only when they agree,
    /// each element (`and_each_element`), so no element past the shorter
    /// one is read.
    fn equal_slices(
        &mut self,
        element: semantic_types::TypeId,
        shared: bool,
        (left, right): (mir::Place, mir::Place),
        span: Span,
    ) -> mir::Operand {
        let flag = mir::Class::I8;
        let left_length = self.second_word(left.clone());
        let left_length = self.load(self.usize, left_length, span);
        let right_length = self.second_word(right.clone());
        let right_length = self.load(self.usize, right_length, span);
        let same = self.compare(
            mir::Comparison::Equal,
            self.usize,
            left_length,
            right_length,
            span,
        );
        let result = self.register_slot(flag, span);
        self.store(flag, mir::Place::whole(result), same, span);
        let [same_length, join] = [(); 2].map(|()| self.new_block(span));
        self.finish(mir::Terminator::Branch {
            condition: same,
            span,
            then: same_length,
            otherwise: join,
        });
        self.block = same_length;
        let through = mir::Step::Through { shared };
        let places = (left.then(through), right.then(through));
        self.and_each_element(element, places, (left_length, None), result, span);
        self.finish(mir::Terminator::Jump(join));
        self.block = join;
        self.load(flag, mir::Place::whole(result), span)
    }

    /// Ands into the flag `result` whether each element of the type
    /// `element` at `left` and `right` is equal (`equal_at`): as many as the
    /// first of `count`, an array's when the second gives it, else a
    /// slice's, read when the program runs.
    fn and_each_element(
        &mut self,
        element: semantic_types::TypeId,
        (left, right): (mir::Place, mir::Place),
        count: (mir::Operand, Option<u64>),
        result: Id<mir::Slot>,
        span: Span,
    ) {
        let flag = mir::Class::I8;
        let (size, _) = layout::layout(self.types, element);
        let (elements, known) = count;
        self.for_each_index(elements, span, |lowering, at| {
            let step = mir::Step::Index {
                index: at,
                size,
                count: known,
            };
            let (left, right) = (left.clone().then(step), right.clone().then(step));
            let equal = lowering.equal_at(element, left, right, span);
            let so_far = lowering.load(flag, mir::Place::whole(result), span);
            let both = lowering.integer(mir::IntegerOp::And, flag, so_far, equal, span);
            lowering.store(flag, mir::Place::whole(result), both, span);
        });
    }

    /// Whether the C strings at `left` and `right` hold the same bytes up to
    /// the zero byte that ends them, read one by one until a pair differs
    /// or both end.
    fn equal_c_strings(&mut self, left: mir::Place, right: mir::Place, span: Span) -> mir::Operand {
        let flag = mir::Class::I8;
        let byte = self
            .class(semantic_types::TypeId::U8)
            .expect("a byte is an integer");
        let through = mir::Step::Through { shared: true };
        let (left, right) = (left.then(through), right.then(through));
        let result = self.register_slot(flag, span);
        let index = self.register_slot(self.usize, span);
        let (no, zero) = (
            mir::Operand::integer(flag, 0),
            mir::Operand::integer(self.usize, 0),
        );
        self.store(flag, mir::Place::whole(result), no, span);
        self.store(self.usize, mir::Place::whole(index), zero, span);
        let [next_byte, at_end, ended, step_on, done] = [(); 5].map(|()| self.new_block(span));
        self.finish(mir::Terminator::Jump(next_byte));
        self.block = next_byte;
        let at = self.load(self.usize, mir::Place::whole(index), span);
        let step = mir::Step::Index {
            index: at,
            size: 1,
            count: None,
        };
        let left_byte = self.load(byte, left.then(step), span);
        let right_byte = self.load(byte, right.then(step), span);
        let same = self.compare(mir::Comparison::Equal, byte, left_byte, right_byte, span);
        self.finish(mir::Terminator::Branch {
            condition: same,
            span,
            then: at_end,
            otherwise: done,
        });
        self.block = at_end;
        let terminator = mir::Operand::integer(byte, 0);
        let last = self.compare(mir::Comparison::Equal, byte, left_byte, terminator, span);
        self.finish(mir::Terminator::Branch {
            condition: last,
            span,
            then: ended,
            otherwise: step_on,
        });
        self.block = ended;
        let yes = mir::Operand::integer(flag, 1);
        self.store(flag, mir::Place::whole(result), yes, span);
        self.finish(mir::Terminator::Jump(done));
        self.block = step_on;
        let one = mir::Operand::integer(self.usize, 1);
        let next = self.integer(mir::IntegerOp::Add, self.usize, at, one, span);
        self.store(self.usize, mir::Place::whole(index), next, span);
        self.finish(mir::Terminator::Jump(next_byte));
        self.block = done;
        self.load(flag, mir::Place::whole(result), span)
    }
}

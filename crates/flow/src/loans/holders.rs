//! How holders and loans are numbered, what each line uses and defines,
//! and the loans each holder holds (`Held`).

use std::ops::Range;

use arena::Id;
use model::DeclarationCopy;
use model::mir;
use model::mir::AccessKind;
use model::mir::Class;
use model::mir::InstructionKind;
use model::mir::LoanWords;
use model::mir::Operand;
use model::mir::Passing;
use model::mir::PlaceRef;
use model::mir::Root;
use model::mir::Slot;
use model::mir::Step;
use model::mir::Terminator;
use source::Span;

use crate::Bits;
use crate::loans::Holder;
use crate::loans::Loan;
use crate::loans::LoanSummary;
use crate::loans::ParameterHolder;
use crate::loans::ParameterLoan;
use crate::loans::holder_ids;
use crate::loans::places::exactly_named_slot;

/// The loans each holder may hold at one point of a function, as pairs in
/// order, none for a holder without one. A table of every holder and every
/// loan, kept for every block, grows with the cube of a function's size.
#[derive(Clone, Default, PartialEq)]
pub(super) struct Held {
    pub(super) pairs: Vec<(Id<Holder>, Id<Loan>)>,
}

impl Held {
    fn pair_range(&self, holder: Id<Holder>) -> Range<usize> {
        let start = self.pairs.partition_point(|pair| pair.0 < holder);
        let end = self.pairs.partition_point(|pair| pair.0 <= holder);
        start..end
    }

    /// The loans of `holder`, in order.
    pub(super) fn loans(&self, holder: Id<Holder>) -> impl Iterator<Item = Id<Loan>> {
        self.pairs[self.pair_range(holder)]
            .iter()
            .map(|pair| pair.1)
    }

    /// All the loans of `holders`, in order.
    pub(super) fn loans_of(&self, holders: impl Iterator<Item = usize>) -> Vec<Id<Loan>> {
        let mut loans: Vec<Id<Loan>> = holders
            .flat_map(|holder| self.loans(Id::from_index(holder)))
            .collect();
        loans.sort_unstable();
        loans.dedup();
        loans
    }

    /// Makes `loans`, in order, all that `holder` holds.
    pub(super) fn set(&mut self, holder: Id<Holder>, loans: &[Id<Loan>]) {
        let row = self.pair_range(holder);
        drop(
            self.pairs
                .splice(row, loans.iter().map(|&loan| (holder, loan))),
        );
    }

    pub(super) fn add(&mut self, holder: Id<Holder>, loan: Id<Loan>) {
        if let Err(position) = self.pairs.binary_search(&(holder, loan)) {
            self.pairs.insert(position, (holder, loan));
        }
    }
}

/// What a loan lent (`Holders::lent`).
pub(super) enum Lent<'b> {
    Borrow(Borrowed<'b>),
    /// What the caller lent through a parameter.
    Parameter(ParameterLoan),
}

/// A `Borrow`, the instruction a loan is.
#[derive(Clone, Copy)]
pub(super) struct Borrowed<'b> {
    pub(super) instruction: Id<mir::Instruction>,
    pub(super) place: PlaceRef<'b>,
    pub(super) size: Option<u64>,
    pub(super) mutable: bool,
    pub(super) words: &'static LoanWords,
}

impl Borrowed<'_> {
    /// The slot it borrowed, when it borrowed the slot's own storage. A
    /// borrow through a pointer is of what the pointer's loans borrowed,
    /// and is judged by those.
    pub(super) fn own_slot(&self) -> Option<Id<Slot>> {
        match self.place.root {
            Root::Slot(slot) if !self.place.is_behind_pointer() => Some(slot),
            _ => None,
        }
    }
}

/// One function's loans and holders, and what each line does to them.
pub(super) struct Holders<'b> {
    pub(super) body: &'b mir::Body,
    pub(super) pointer_bytes: u64,
    summary_of: &'b dyn Fn(DeclarationCopy) -> Option<&'b LoanSummary>,
    pub(super) borrows: Vec<Id<mir::Instruction>>, // each `Borrow` loan's instruction
    /// Where the holders of each slot, then of each instruction's value,
    /// then of a result kept in memory, then of what each parameter holder
    /// points to start; last, how many there are. Read only here: the
    /// other files ask the lookups below.
    holder_starts: Vec<usize>,
    /// By slot, the borrows of places through a pointer in it (`&mut r.*`),
    /// whose loans a write to that pointer ends.
    pub(super) borrows_through: Vec<Vec<Id<mir::Instruction>>>,
}

/// What a holder belongs to: the section of the numbering it is in.
pub(super) enum HolderOf {
    /// The `index`th of the slot's holders.
    Slot {
        slot: Id<Slot>,
        index: usize,
    },
    Value(Id<mir::Instruction>),
    /// A result kept in memory.
    Result,
    /// What a parameter holder points to, the caller's memory.
    Pointee,
}

impl<'b> Holders<'b> {
    pub(super) fn new(
        body: &'b mir::Body,
        pointer_bytes: u64,
        summary_of: &'b dyn Fn(DeclarationCopy) -> Option<&'b LoanSummary>,
        borrows: Vec<Id<mir::Instruction>>,
    ) -> Self {
        let mut holder_count = 0;
        // A start per slot and per instruction, one each for the result
        // and the pointees, and the end.
        let mut holder_starts = Vec::with_capacity(body.slots.len() + body.instructions.len() + 3);
        holder_starts.push(holder_count);
        for slot in body.slots.ids() {
            holder_count += body.slots[slot].holders.len();
            holder_starts.push(holder_count);
        }
        for id in body.instructions.ids() {
            let gives_pointer = body.class_of(Operand::Value(id)) == Some(Class::Pointer);
            let holds = matches!(
                body.instructions[id].kind,
                InstructionKind::Borrow { .. }
                    | InstructionKind::Load { .. }
                    | InstructionKind::Call { .. }
            );
            holder_count += usize::from(gives_pointer && holds);
            holder_starts.push(holder_count);
        }
        let in_memory = matches!(body.signature.result, Some(Passing::Memory { .. }));
        holder_count += usize::from(in_memory && body.returned.is_some());
        holder_starts.push(holder_count);
        // The parameters' slots come first, so their holders do too.
        holder_count += holder_starts[body.signature.parameters.len()];
        holder_starts.push(holder_count);
        let mut borrows_through = vec![Vec::new(); body.slots.len()];
        for &borrow in &borrows {
            if let InstructionKind::Borrow { place, .. } = &body.instructions[borrow].kind
                && let Root::Slot(slot) = place.root
                && place.steps.iter().any(Step::is_through)
            {
                borrows_through[slot.index()].push(borrow);
            }
        }
        Holders {
            body,
            pointer_bytes,
            summary_of,
            borrows,
            holder_starts,
            borrows_through,
        }
    }

    pub(super) fn holder_count(&self) -> usize {
        self.holder_starts[self.holder_starts.len() - 1]
    }

    /// The set of `holders`, to walk a block with.
    pub(super) fn live_set(&self, holders: &[Id<Holder>]) -> Bits<Holder> {
        let mut live = Bits::new(self.holder_count());
        holders.iter().for_each(|&holder| live.set(holder));
        live
    }

    fn holders_at(&self, index: usize) -> Range<usize> {
        self.holder_starts[index]..self.holder_starts[index + 1]
    }

    /// All the holders of `slot`; of a parameter's, when it is the slot at
    /// the parameter's position.
    pub(super) fn holders_of_slot(&self, slot: Id<Slot>) -> Range<usize> {
        self.holders_at(slot.index())
    }

    pub(super) fn holder_of(&self, holder: Id<Holder>) -> HolderOf {
        let index = (self.holder_starts).partition_point(|&start| start <= holder.index()) - 1;
        let slots = self.body.slots.len();
        let instructions = self.body.instructions.len();
        if index < slots {
            let index_in_slot = holder.index() - self.holder_starts[index];
            HolderOf::Slot {
                slot: Id::from_index(index),
                index: index_in_slot,
            }
        } else if index < slots + instructions {
            HolderOf::Value(Id::from_index(index - slots))
        } else if index == slots + instructions {
            HolderOf::Result
        } else {
            HolderOf::Pointee
        }
    }

    pub(super) fn value_holders(&self, value: Id<mir::Instruction>) -> Range<usize> {
        self.holders_at(self.body.slots.len() + value.index())
    }

    /// The holder of `value`, which gives a pointer that may hold a loan.
    pub(super) fn value_holder(&self, value: Id<mir::Instruction>) -> Id<Holder> {
        let holders = self.value_holders(value);
        assert_eq!(
            holders.len(),
            1,
            "the value gives a pointer that may hold a loan"
        );
        Id::from_index(holders.start)
    }

    /// The holder of a result kept in memory, if it may hold a loan.
    pub(super) fn result_holders(&self) -> Range<usize> {
        self.holders_at(self.body.slots.len() + self.body.instructions.len())
    }

    /// The holder of what stores through the parameter holder `of` put
    /// where it points, the caller's memory, which no slot here is.
    pub(super) fn pointee_holder(&self, of: ParameterHolder) -> Id<Holder> {
        let parameters = self.holders_at(self.body.slots.len() + self.body.instructions.len() + 1);
        let holder = parameters.start + self.holders_of_slot(of.slot()).start + of.holder as usize;
        assert!(
            holder < parameters.end,
            "a parameter holder has a pointee holder"
        );
        Id::from_index(holder)
    }

    /// The holders of `slot` whose offset is in `bytes`.
    fn slot_holders(&self, slot: Id<Slot>, bytes: &Range<u64>) -> Range<usize> {
        let holders = &self.body.slots[slot].holders;
        let first = holders.partition_point(|holder| holder.offset < bytes.start);
        let end = holders.partition_point(|holder| holder.offset < bytes.end);
        let start = self.holders_of_slot(slot).start;
        start + first..start + end
    }

    /// The holders a `return` ending `block` hands back, used there, and
    /// the `return`'s span; none when the result holds no loan, as a raw
    /// pointer does not.
    pub(super) fn returned_holders(&self, block: Id<mir::Block>) -> Option<(Range<usize>, Span)> {
        let Terminator::Return { value, span } = &self.body.blocks[block].terminator else {
            return None;
        };
        self.body.returned?;
        let holders = match value {
            Some(value) => self.operand_holders(*value),
            None => self.result_holders(),
        };
        (!holders.is_empty()).then_some((holders, *span))
    }

    pub(super) fn operand_holders(&self, operand: Operand) -> Range<usize> {
        match operand {
            Operand::Value(value) => self.value_holders(value),
            Operand::Constant { .. } | Operand::Parameter(_) | Operand::Global(_) => 0..0,
        }
    }

    /// The holders in `place`, `width` bytes or all there are when `None`:
    /// those in its slot's bytes; for a place through a pointer, that
    /// pointer's.
    pub(super) fn place_holders(&self, place: PlaceRef, width: Option<u64>) -> Range<usize> {
        match place.root {
            // Most slots hold no pointer: none of their bytes need finding.
            Root::Slot(slot) if self.body.slots[slot].holders.is_empty() => {
                let start = self.holders_of_slot(slot).start;
                start..start
            }
            Root::Slot(slot) => {
                self.slot_holders(slot, &self.first_level(place.steps, width).span())
            }
            Root::At(pointer) => self.operand_holders(pointer),
            Root::Result => 0..0, // the caller's memory, reached by no reference here
        }
    }

    /// The holders a call's argument passes: a register's, or those of the
    /// memory a copy passed by its address is in.
    pub(super) fn summary(&self, callee: &mir::Callee) -> Option<&'b LoanSummary> {
        match callee {
            mir::Callee::Function(function) => (self.summary_of)(*function),
            mir::Callee::Pointer(_) => None,
        }
    }

    /// The holder a call with `arguments` passes as the parameter holder `of`.
    pub(super) fn argument_holder(&self, arguments: &[Operand], of: ParameterHolder) -> Id<Holder> {
        let holders = self.argument_holders(arguments[of.position as usize]);
        // The argument has the parameter's type, so its holders are the
        // parameter's, in order.
        let holder = holders.start + of.holder as usize;
        assert!(
            holder < holders.end,
            "an argument has its parameter's holders"
        );
        Id::from_index(holder)
    }

    pub(super) fn argument_holders(&self, argument: Operand) -> Range<usize> {
        match argument {
            Operand::Value(id) => match &self.body.instructions[id].kind {
                InstructionKind::Address { place, size } => {
                    self.place_holders(place.as_place_ref(), Some(*size))
                }
                _ => self.value_holders(id),
            },
            Operand::Constant { .. } | Operand::Parameter(_) | Operand::Global(_) => 0..0,
        }
    }

    /// The holders of the `arguments` a call of the signature `signature`
    /// passes that its origins name (`in`): what its returned pointer may
    /// point into.
    pub(super) fn origin_holders(
        &self,
        signature: u32,
        arguments: &[Operand],
    ) -> Vec<Range<usize>> {
        (self.body.signatures[signature as usize].origins.iter())
            .map(|&position| self.argument_holders(arguments[position as usize]))
            .collect()
    }

    /// The holders of the `arguments` a call of `callee`, of the signature
    /// `signature`, keeps loans of past its end: by the callee's summary,
    /// those whose own loans its result or its stores pass on; else those
    /// its origins name (`in`).
    pub(super) fn kept_holders(
        &self,
        callee: &mir::Callee,
        signature: u32,
        arguments: &[Operand],
    ) -> Vec<Range<usize>> {
        let Some(summary) = self.summary(callee) else {
            return self.origin_holders(signature, arguments);
        };
        let stored = summary.stores.iter().map(|store| &store.loan);
        (summary.result.iter().chain(stored))
            .filter(|loan| !loan.pointee)
            .map(|loan| {
                let holder = self.argument_holder(arguments, loan.of).index();
                holder..holder + 1
            })
            .collect()
    }

    /// The holders the instruction `id` uses: those under a place it reads,
    /// the pointer a place it writes or takes the address of goes through,
    /// and those of each operand. Reading `p.second` uses only the holders
    /// of `p.second`, so what `p.first` holds may be changed meanwhile. A
    /// `Moved` follows the read it marks, so it uses nothing more.
    pub(super) fn uses(&self, id: Id<mir::Instruction>, mut used: impl FnMut(Id<Holder>)) {
        let mut use_range = |range: Range<usize>| holder_ids(range).for_each(&mut used);
        let through = |place: PlaceRef| {
            if place.is_behind_pointer() {
                self.place_holders(place, None)
            } else {
                0..0
            }
        };
        let kind = &self.body.instructions[id].kind;
        kind.accesses(|access| match access.kind {
            AccessKind::Read | AccessKind::Borrow { .. } => {
                let width = access.width(self.pointer_bytes);
                use_range(self.place_holders(access.place, width));
            }
            AccessKind::Write | AccessKind::Address => use_range(through(access.place)),
            AccessKind::Move | AccessKind::End => {}
        });
        match kind {
            InstructionKind::Call {
                callee, arguments, ..
            } => {
                if let mir::Callee::Pointer(pointer) = callee {
                    use_range(self.operand_holders(*pointer));
                }
                for &argument in arguments {
                    use_range(self.argument_holders(argument));
                }
            }
            _ => kind.operands(|operand| use_range(self.operand_holders(operand))),
        }
    }

    /// The holders the instruction `id` gives a new value: its own value,
    /// or those of the place it writes when it replaces them.
    pub(super) fn defines(&self, id: Id<mir::Instruction>) -> Range<usize> {
        let mut written = None;
        self.body.instructions[id].kind.accesses(|access| {
            if let AccessKind::Write = access.kind {
                written = Some((access.place, access.width(self.pointer_bytes)));
            }
        });
        match written {
            Some((place, width)) if exactly_named_slot(place).is_some() => {
                self.place_holders(place, width)
            }
            Some(_) => 0..0,
            None => self.value_holders(id),
        }
    }

    pub(super) fn loan(&self, borrow: Id<mir::Instruction>) -> Id<Loan> {
        let loan = self
            .borrows
            .partition_point(|other| other.index() < borrow.index());
        Id::from_index(loan)
    }

    /// The two loans of `holder`, one of a parameter's: what the caller
    /// passed in it, then what that points to holds (`ParameterLoan`).
    pub(super) fn parameter_loans(&self, holder: Id<Holder>) -> [Id<Loan>; 2] {
        let first = self.borrows.len() + 2 * holder.index();
        [Id::from_index(first), Id::from_index(first + 1)]
    }

    /// How many loans there are: the borrows, then two for each holder of
    /// a parameter (`parameter_loans`).
    pub(super) fn loan_count(&self) -> usize {
        let parameters = self.body.signature.parameters.len();
        self.borrows.len() + 2 * self.holder_starts[parameters]
    }

    pub(super) fn lent(&self, loan: Id<Loan>) -> Lent<'b> {
        let Some(&instruction) = self.borrows.get(loan.index()) else {
            let index = loan.index() - self.borrows.len();
            let HolderOf::Slot {
                slot,
                index: holder,
            } = self.holder_of(Id::from_index(index / 2))
            else {
                unreachable!("a parameter loan's holder is a parameter's")
            };
            return Lent::Parameter(ParameterLoan {
                of: ParameterHolder {
                    position: slot.index() as u32,
                    holder: holder as u32,
                },
                pointee: index % 2 == 1,
            });
        };
        Lent::Borrow(self.borrowed(instruction))
    }

    pub(super) fn borrowed(&self, borrow: Id<mir::Instruction>) -> Borrowed<'b> {
        let InstructionKind::Borrow {
            place,
            size,
            mutable,
            words,
        } = &self.body.instructions[borrow].kind
        else {
            unreachable!("a loan's instruction is a `Borrow`")
        };
        Borrowed {
            instruction: borrow,
            place: place.as_place_ref(),
            size: *size,
            mutable: *mutable,
            words,
        }
    }
}

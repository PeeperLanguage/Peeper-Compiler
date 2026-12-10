//! The two dataflow passes, liveness and held loans, over only the lines
//! that can give, use or break a loan.

use std::ops::Range;

use arena::Id;

use crate::Bits;
use crate::dataflow;
use crate::loans::Holder;
use crate::loans::Loan;
use crate::loans::LoanSummary;
use crate::loans::Loans;
use crate::loans::ParameterHolder;
use crate::loans::ParameterLoan;
use crate::loans::holder_ids;
use crate::loans::holders::Borrowed;
use crate::loans::holders::Held;
use crate::loans::holders::HolderOf;
use crate::loans::holders::Holders;
use crate::loans::holders::Lent;
use crate::loans::places::exactly_named_slot;
use crate::loans::places::known_until_through;
use crate::predecessors;

/// What is in `a` or `b`, both in order, in order and once each.
pub(super) fn sorted_union<T: Copy + Ord>(a: &[T], b: &[T]) -> Vec<T> {
    let mut union = a.to_vec();
    union.extend_from_slice(b);
    union.sort_unstable();
    union.dedup();
    union
}

/// The steps of `place` after the first pointer it goes through: its
/// root's, for a place at a pointer or in the caller's memory (`Result`);
/// `None` when it goes through none.
fn after_first_pointer(place: mir::PlaceRef<'_>) -> Option<&[mir::Step]> {
    match place.root {
        mir::Root::At(_) | mir::Root::Result => Some(place.steps),
        mir::Root::Slot(_) => {
            let at = place.steps.iter().position(mir::Step::is_through)?;
            Some(&place.steps[at + 1..])
        }
    }
}

/// Whether `place` goes through a shared pointer after the first pointer.
fn passes_shared_pointer(place: mir::PlaceRef) -> bool {
    after_first_pointer(place).is_some_and(|after| {
        (after.iter()).any(|step| matches!(step, mir::Step::Through { shared: true }))
    })
}

/// The place and width `kind` writes when it stores a value that may hold
/// a loan (`holds_loans`) behind a pointer other than the result's, where
/// the loan check must follow the pointer to see who holds the loan, and
/// the place's steps after that pointer.
pub(super) fn loan_stored_behind_pointer(
    kind: &mir::InstructionKind,
    pointer_bytes: u64,
) -> Option<(mir::PlaceRef<'_>, u64, &[mir::Step])> {
    let (place, width) = match kind {
        mir::InstructionKind::Store {
            class,
            place,
            holds_loans: true,
            ..
        } => (place, class.bytes(pointer_bytes)),
        mir::InstructionKind::Copy {
            to,
            size,
            holds_loans: true,
            ..
        } => (to, *size),
        _ => return None,
    };
    let place = place.as_place_ref();
    let after = behind_followed_pointer(place)?;
    Some((place, width, after))
}

/// When a write to `place` lands behind a pointer the loan check must
/// follow, the place's steps after it: any but the caller's memory for the
/// result, which no reference here reaches.
fn behind_followed_pointer(place: mir::PlaceRef<'_>) -> Option<&[mir::Step]> {
    match place.root {
        mir::Root::Result => None,
        _ => after_first_pointer(place),
    }
}

/// One store an instruction makes behind a pointer
/// (`Holders::stores_behind_pointers`).
pub(super) struct StoreBehindPointer {
    /// Where it lands; `None` where the loan check cannot follow it
    /// (`Holders::stored_through`).
    pub(super) reached: Option<Reached>,
    /// The loans the stored value holds.
    pub(super) loans: Vec<Id<Loan>>,
}

/// Where a write behind a pointer lands (`Holders::stored_through`).
pub(super) struct Reached {
    /// The pointer's own holders, which hold what it points to holds.
    pointer: Range<usize>,
    /// The holders of each variable here it may point into.
    variables: Vec<Range<usize>>,
    /// The parameter holders whose pointee, the caller's memory, it may be.
    pub(super) parameters: Vec<ParameterHolder>,
}

impl<'b> Holders<'b> {
    /// By block, in order, the lines that can give, use or break a loan:
    /// each that defines or uses a holder, writes a place with one, or
    /// accesses a borrowed slot, and each borrow and call. Any other changes nothing
    /// the walks track, and most do not: they read and write slots no
    /// loan reaches, such as a loop's count. A loan is broken only by an
    /// access to its own slot.
    pub(super) fn lines_that_matter(&self) -> Vec<Box<[Id<mir::Instruction>]>> {
        let body = self.body;
        let mut borrowed = Bits::new(body.slots.len());
        for &borrow in &self.borrows {
            if let mir::InstructionKind::Borrow { place, .. } = &body.instructions[borrow].kind
                && let mir::Root::Slot(slot) = place.root
            {
                borrowed.set(slot);
            }
        }
        let matters = |id: Id<mir::Instruction>| {
            let kind = &body.instructions[id].kind;
            let gives_or_breaks = match kind {
                mir::InstructionKind::Borrow { .. } | mir::InstructionKind::Call { .. } => true,
                _ => {
                    let mut found = false;
                    kind.accesses(|access| {
                        let width = access.width(self.pointer_bytes);
                        found |= matches!(access.place.root, mir::Root::Slot(slot) if borrowed.has(slot))
                            || (matches!(access.kind, mir::AccessKind::Write)
                                && !self.place_holders(access.place, width).is_empty());
                    });
                    found
                }
            };
            let mut uses_holder = false;
            if !gives_or_breaks {
                self.uses(id, |_| uses_holder = true);
            }
            gives_or_breaks || uses_holder || !self.defines(id).is_empty()
        };
        (body.blocks.ids())
            .map(|block| {
                (body.lists.items(body.blocks[block].instructions))
                    .filter(|&id| matters(id))
                    .collect()
            })
            .collect()
    }

    /// `held`, the loans of each holder, after the instruction `id`. What
    /// is not listed gives no value that holds a loan.
    pub(super) fn step_held(
        &self,
        held: &mut Held,
        id: Id<mir::Instruction>,
    ) -> Vec<StoreBehindPointer> {
        let kind = &self.body.instructions[id].kind;
        let target = holder_ids(self.value_holders(id)).next();
        // What a call returns holds what was passed before its stores.
        let returned = match kind {
            mir::InstructionKind::Call {
                callee,
                signature,
                arguments,
                result,
            } if result.is_some() || target.is_some() => {
                let summary = self.summary(callee);
                Some(self.call_result_loans(held, summary, *signature, arguments))
            }
            _ => None,
        };
        // Both transfer and diagnostics need the same effects from before `id`.
        let stores = self.stores_behind_pointers(held, id);
        for store in &stores {
            if let Some(reached) = &store.reached {
                self.add_stored(held, reached, &store.loans);
            }
        }
        match kind {
            // Stored behind a pointer: added above.
            mir::InstructionKind::Store { place, .. }
            | mir::InstructionKind::Copy { to: place, .. }
                if behind_followed_pointer(place.as_place_ref()).is_some() => {}
            mir::InstructionKind::Store {
                class,
                place,
                value,
                ..
            } => {
                let (source, given) = self.store_source(*value);
                let width = class.bytes(self.pointer_bytes);
                self.step_write(held, place.as_place_ref(), width, &[source], true, &given);
            }
            mir::InstructionKind::Copy { to, from, size, .. } => {
                let (to, from) = (to.as_place_ref(), from.as_place_ref());
                if from.is_behind_pointer() {
                    let loans = self.read_loans(held, from, *size);
                    self.step_write(held, to, *size, &[], false, &loans);
                } else {
                    let sources = [self.place_holders(from, Some(*size))];
                    let paired = exactly_named_slot(from).is_some();
                    self.step_write(held, to, *size, &sources, paired, &[]);
                }
            }
            mir::InstructionKind::Load { class, place } if let Some(target) = target => {
                let width = class.bytes(self.pointer_bytes);
                held.set(target, &self.read_loans(held, place.as_place_ref(), width));
            }
            // What the place holds, or goes through, stays borrowed while
            // the new reference is in use. Past a shared pointer, what that
            // points to cannot change while anything else could reach it,
            // so the pointers before it need not stay borrowed: the new
            // reference needs only what they hold.
            mir::InstructionKind::Borrow { place, size, .. } => {
                let place = place.as_place_ref();
                let mut loans = held.loans_of(self.place_holders(place, *size));
                if passes_shared_pointer(place) {
                    loans = self.pointee_loans(held, loans);
                }
                let holder = self.value_holder(id);
                held.set(holder, &loans);
                held.add(holder, self.loan(id));
            }
            mir::InstructionKind::Call { result, .. } => match (result, target, returned) {
                (Some((place, size)), _, Some(loans)) => {
                    let place = place.as_place_ref();
                    self.step_write(held, place, *size, &[], false, &loans);
                }
                (None, Some(target), Some(loans)) => held.set(target, &loans),
                _ => {}
            },
            _ => {}
        }
        stores
    }

    /// `held` after `width` bytes are written to `place` from the holders
    /// `sources`, each holder of the place given those of the source
    /// holder at its position when `paired` and both have as many, else all
    /// their loans; and the loans `given` too: a parameter's, or what a call
    /// returns. Holders may share bytes, so the same bytes read as a part
    /// and as the whole may have different numbers of them.
    ///
    /// When the place names its holders exactly (`exactly_named_slot`), as a variable or a field
    /// does, the write replaces what each held, and ends each loan of a
    /// place through them: a store to `r` repoints it, so `r.*` no longer
    /// names what a loan of it borrowed, and what it points into stays
    /// borrowed by the loans its reference took from `r`. An element only
    /// the program picks may be any of them, so each adds what the value
    /// holds, as a result kept in memory does.
    fn step_write(
        &self,
        held: &mut Held,
        place: mir::PlaceRef,
        width: u64,
        sources: &[Range<usize>],
        paired: bool,
        given: &[Id<Loan>],
    ) {
        assert!(
            behind_followed_pointer(place).is_none(),
            "a store behind a pointer is added by `stores_behind_pointers`, \
             and a call writes its result to a new place (`lower_into`)"
        );
        let all = || held.loans_of(sources.iter().cloned().flatten());
        let targets = match place.root {
            mir::Root::Result => self.result_holders(),
            _ => self.place_holders(place, Some(width)),
        };
        let Some(slot) = exactly_named_slot(place) else {
            let loans = all();
            for holder in holder_ids(targets) {
                for &loan in loans.iter().chain(given) {
                    held.add(holder, loan);
                }
            }
            return;
        };
        let count: usize = sources.iter().map(ExactSizeIterator::len).sum();
        let shared = (!paired || count != targets.len()).then(all);
        let mut paired_sources = (sources.iter().cloned().flatten()).map(Id::from_index);
        for holder in holder_ids(targets) {
            let mut loans: Vec<Id<Loan>> = match (&shared, paired_sources.next()) {
                (Some(loans), _) => loans.clone(),
                (None, Some(source)) => held.loans(source).collect(),
                (None, None) => Vec::new(),
            };
            loans.extend_from_slice(given);
            held.set(holder, &loans);
        }
        // Each loan of a place through a pointer in the bytes written,
        // reached by bytes known while compiling.
        let written = self.first_level(place.steps, Some(width));
        let under_place = |&&borrow: &&Id<mir::Instruction>| {
            let borrowed = self.borrowed(borrow);
            let pointer = self.first_level(borrowed.place.steps, None).span();
            let written = written.span();
            known_until_through(borrowed.place.steps)
                && written.start <= pointer.start
                && pointer.end <= written.end
        };
        let ended: Vec<Id<Loan>> = (self.borrows_through[slot.index()].iter())
            .filter(under_place)
            .map(|&borrow| self.loan(borrow))
            .collect();
        if !ended.is_empty() {
            held.pairs.retain(|pair| !ended.contains(&pair.1));
        }
    }

    /// The loans a value of `width` bytes read out of `place` holds: those
    /// of its holders, of any of several elements it may have come from;
    /// from behind a pointer, only what was stored there held
    /// (`pointee_loans`).
    fn read_loans(&self, held: &Held, place: mir::PlaceRef, width: u64) -> Vec<Id<Loan>> {
        let loans = held.loans_of(self.place_holders(place, Some(width)));
        if place.is_behind_pointer() {
            self.pointee_loans(held, loans)
        } else {
            loans
        }
    }

    /// The stores the instruction `id` makes behind a pointer, by what
    /// `held` holds before it (`loan_stored_behind_pointer`): of a value that
    /// may hold a loan, where what the pointer points to may be any of its
    /// borrowed places, and what a parameter points to, whose caller adds
    /// them to its own (`ParameterStore`); or, for a call, each its
    /// callee's summary makes through an argument (`LoanSummary::stores`).
    fn stores_behind_pointers(
        &self,
        held: &Held,
        id: Id<mir::Instruction>,
    ) -> Vec<StoreBehindPointer> {
        let kind = &self.body.instructions[id].kind;
        if let Some((place, width, after)) = loan_stored_behind_pointer(kind, self.pointer_bytes) {
            let loans = match kind {
                mir::InstructionKind::Store { value, .. } => {
                    let (source, given) = self.store_source(*value);
                    let mut loans = held.loans_of(source);
                    loans.extend(given);
                    loans
                }
                mir::InstructionKind::Copy { from, size, .. } => {
                    self.read_loans(held, from.as_place_ref(), *size)
                }
                _ => unreachable!("only a store or a copy stores behind a pointer"),
            };
            let pointer = self.place_holders(place, Some(width));
            let reached = self.stored_through(held, pointer, after, Some(width));
            return vec![StoreBehindPointer { reached, loans }];
        }
        let mir::InstructionKind::Call {
            callee, arguments, ..
        } = kind
        else {
            return Vec::new();
        };
        let stores = self
            .summary(callee)
            .map_or(&[][..], |summary| &summary.stores);
        (stores.iter())
            .map(|store| {
                let pointer = self.argument_holder(arguments, store.into).index();
                StoreBehindPointer {
                    reached: self.stored_through(held, pointer..pointer + 1, &[], None),
                    loans: self.passed_loans(held, arguments, store.loan),
                }
            })
            .collect()
    }

    /// Where a write of `width` bytes at the steps `after` in what the
    /// holders `pointer` point to lands, all of it when `width` is `None`.
    /// A loan the pointer took from what a place it borrowed holds
    /// (`taken_from_held`) points deeper, to a value of another type, as no
    /// type holds itself (T0013), so the write misses it, as it does what a
    /// parameter points to holds when it came with the parameter's own loan. A borrow through one pointer (`&mut r.*`) came
    /// with that pointer's loans, which say where it points; it may point
    /// into a field of what they borrowed, so the write may reach all of
    /// each. `None` when the pointer may point where neither a variable
    /// here nor what a parameter points to is.
    fn stored_through(
        &self,
        held: &Held,
        pointer: Range<usize>,
        after: &[mir::Step],
        width: Option<u64>,
    ) -> Option<Reached> {
        if after.iter().any(mir::Step::is_through) {
            return None;
        }
        let loans = held.loans_of(pointer.clone());
        let mut reached = Reached {
            pointer,
            variables: Vec::new(),
            parameters: Vec::new(),
        };
        let own: Vec<Id<Loan>> = (loans.iter().copied())
            .filter(|&loan| !self.taken_from_held(held, &loans, loan))
            .collect();
        let reborrowed = (own.iter()).any(|&loan| {
            matches!(self.lent(loan), Lent::Borrow(borrowed) if borrowed.place.is_behind_pointer())
        });
        for &loan in &own {
            match self.lent(loan) {
                Lent::Parameter(parameter) if parameter.pointee => {
                    let passed = ParameterLoan {
                        pointee: false,
                        ..parameter
                    };
                    let with_passed = (loans.iter()).any(
                        |&other| matches!(self.lent(other), Lent::Parameter(lent) if lent == passed),
                    );
                    if !with_passed {
                        return None;
                    }
                }
                Lent::Parameter(parameter) => reached.parameters.push(parameter.of),
                Lent::Borrow(borrowed) if borrowed.place.is_behind_pointer() => {
                    let pointers = usize::from(matches!(borrowed.place.root, mir::Root::At(_)))
                        + (borrowed.place.steps.iter())
                            .filter(|step| step.is_through())
                            .count();
                    if pointers != 1 || borrowed.place.root == mir::Root::Result {
                        return None;
                    }
                }
                Lent::Borrow(borrowed) if reborrowed => {
                    (reached.variables).push(self.place_holders(borrowed.place, borrowed.size));
                }
                // Past the arms above: a borrow of a variable's own storage.
                Lent::Borrow(borrowed) => {
                    let steps: Vec<mir::Step> = (borrowed.place.steps.iter().chain(after))
                        .copied()
                        .collect();
                    let written = mir::PlaceRef {
                        root: borrowed.place.root,
                        steps: &steps,
                    };
                    (reached.variables).push(self.place_holders(written, width.or(borrowed.size)));
                }
            }
        }
        (!reached.variables.is_empty() || !reached.parameters.is_empty()).then_some(reached)
    }

    /// The slot `loan` borrowed, and the borrow, when it is a borrow of a
    /// slot's own storage, not of memory behind a pointer.
    fn borrowed_variable(&self, loan: Id<Loan>) -> Option<(Id<mir::Slot>, Borrowed<'b>)> {
        match self.lent(loan) {
            Lent::Borrow(borrowed) => Some((borrowed.own_slot()?, borrowed)),
            Lent::Parameter(_) => None,
        }
    }

    /// Whether `loan`, one of a pointer's `loans`, came with another of
    /// them: it is held in the place that one borrowed, or in what the
    /// parameter it was passed points to (`pointee_holder`). The others are
    /// the pointer's own, what it points to.
    fn taken_from_held(&self, held: &Held, loans: &[Id<Loan>], loan: Id<Loan>) -> bool {
        (loans.iter()).any(|&other| {
            other != loan
                && match self.lent(other) {
                    Lent::Parameter(parameter) if !parameter.pointee => held
                        .loans(self.pointee_holder(parameter.of))
                        .any(|held| held == loan),
                    Lent::Parameter(_) => false,
                    Lent::Borrow(_) => {
                        self.borrowed_variable(other).is_some_and(|(_, borrowed)| {
                            let holders = self.place_holders(borrowed.place, borrowed.size);
                            held.loans_of(holders).contains(&loan)
                        })
                    }
                }
        })
    }

    /// The loans a call with `arguments` lends as `parameter`.
    fn passed_loans(
        &self,
        held: &Held,
        arguments: &[mir::Operand],
        parameter: ParameterLoan,
    ) -> Vec<Id<Loan>> {
        let passed = held
            .loans(self.argument_holder(arguments, parameter.of))
            .collect();
        if parameter.pointee {
            self.pointee_loans(held, passed)
        } else {
            passed
        }
    }

    /// The loans what a call returns holds: by its callee's `summary`, those
    /// of its arguments the summary names (`ParameterLoan`); else all the
    /// loans of the arguments its origins name (`in`).
    fn call_result_loans(
        &self,
        held: &Held,
        summary: Option<&LoanSummary>,
        signature: u32,
        arguments: &[mir::Operand],
    ) -> Vec<Id<Loan>> {
        let Some(summary) = summary else {
            let sources = self.origin_holders(signature, arguments);
            return held.loans_of(sources.into_iter().flatten());
        };
        let mut loans: Vec<Id<Loan>> = (summary.result.iter())
            .flat_map(|&parameter| self.passed_loans(held, arguments, parameter))
            .collect();
        loans.sort_unstable();
        loans.dedup();
        loans
    }

    /// `held` after `loans` are stored where `reached` says a write lands.
    fn add_stored(&self, held: &mut Held, reached: &Reached, loans: &[Id<Loan>]) {
        let pointees = (reached.parameters.iter()).map(|&of| self.pointee_holder(of).index());
        let holders = std::iter::once(&reached.pointer)
            .chain(&reached.variables)
            .cloned()
            .flat_map(holder_ids)
            .chain(pointees.map(Id::from_index));
        for holder in holders {
            for &loan in loans {
                held.add(holder, loan);
            }
        }
    }

    /// The operand's holders and the direct loans of a register parameter,
    /// which do not come from the current held state.
    fn store_source(&self, value: mir::Operand) -> (Range<usize>, Vec<Id<Loan>>) {
        let given = match value {
            mir::Operand::Parameter(index) => {
                holder_ids(self.holders_of_slot(Id::from_index(index as usize)))
                    .flat_map(|holder| self.parameter_loans(holder))
                    .collect()
            }
            _ => Vec::new(),
        };
        (self.operand_holders(value), given)
    }

    /// Keeps in `held` only the loans of holders `is_live` says are used
    /// again, and of the holders of each variable a kept loan borrowed: a
    /// pointer to a variable reads what its holders hold (`pointee_loans`)
    /// however long ago they were last used.
    pub(super) fn keep_used(&self, held: &mut Held, is_live: impl Fn(Id<Holder>) -> bool) {
        let slot_count = self.body.slots.len();
        let mut pointed: Bits<mir::Slot> = Bits::new(slot_count);
        let mut pending: Vec<Id<Holder>> = (held.pairs.iter())
            .map(|pair| pair.0)
            .filter(|&holder| is_live(holder))
            .collect();
        pending.dedup();
        while let Some(holder) = pending.pop() {
            for loan in held.loans(holder) {
                let Some((slot, _)) = self.borrowed_variable(loan) else {
                    continue;
                };
                if !pointed.has(slot) {
                    pointed.set(slot);
                    pending.extend(holder_ids(self.holders_of_slot(slot)));
                }
            }
        }
        // What a parameter's pointee holds is read through any pointer to
        // it, and there are few: they are all kept.
        held.pairs.retain(|pair| {
            is_live(pair.0)
                || match self.holder_of(pair.0) {
                    HolderOf::Pointee => true,
                    HolderOf::Slot { slot, .. } => pointed.has(slot),
                    HolderOf::Value(_) | HolderOf::Result => false,
                }
        });
    }

    /// Of `loans`, a pointer's, those a value copied out of what it points
    /// to may need: those it took from what it points to, and those of what
    /// a parameter points to (`ParameterLoan::pointee`).
    /// The pointer's own borrows are not needed: the value points where it
    /// pointed when it was stored.
    fn pointee_loans(&self, held: &Held, loans: Vec<Id<Loan>>) -> Vec<Id<Loan>> {
        let kept = |&loan: &Id<Loan>| {
            matches!(
                self.lent(loan),
                Lent::Parameter(ParameterLoan { pointee: true, .. })
            ) || self.taken_from_held(held, &loans, loan)
        };
        loans.iter().copied().filter(kept).collect()
    }

    /// `live`, the holders used later, before the instruction `id` runs.
    /// `flipped` is given each holder whose bit changes, once per change, so
    /// toggling them all gives back `live` after `id`.
    pub(super) fn step_live(
        &self,
        live: &mut Bits<Holder>,
        id: Id<mir::Instruction>,
        mut flipped: impl FnMut(Id<Holder>),
    ) {
        for holder in holder_ids(self.defines(id)) {
            if live.has(holder) {
                live.clear(holder);
                flipped(holder);
            }
        }
        self.uses(id, |holder| {
            if !live.has(holder) {
                live.set(holder);
                flipped(holder);
            }
        });
    }
}

impl<'b> Loans<'b> {
    /// The live holders where each block ends, in order: those used later on
    /// some path. Found from every block, not only those that leave the
    /// function: a block of an endless `for {}` reaches no exit. A `return`
    /// block, which nothing follows, ends with its returned value in use.
    /// Few holders are live where a block ends, and a set of every holder
    /// kept for every block would grow with the blocks times the holders.
    /// Where many stay live across many blocks a list costs more than a set:
    /// 3,000 references live across 3,000 branches take 154 MB and 1.9 s, with
    /// sets 124 MB and 1.0 s.
    pub(super) fn live_at_ends(&self) -> Vec<Vec<Id<Holder>>> {
        let body = self.holders.body;
        let predecessors = predecessors(body);
        let ends = dataflow(
            body.blocks.len(),
            body.blocks.ids().map(|block| {
                let returned = self
                    .holders
                    .returned_holders(block)
                    .map_or(0..0, |(returned, _)| returned);
                (block, holder_ids(returned).collect())
            }),
            |block| predecessors[block.index()].iter().copied(),
            |block, live: &mut Vec<Id<Holder>>| {
                let mut walked = self.holders.live_set(live);
                for &id in self.lines[block.index()].iter().rev() {
                    self.holders.step_live(&mut walked, id, |_| {});
                }
                *live = walked.ids().collect();
            },
            |a, b| sorted_union(a, b),
        );
        (ends.into_iter())
            .map(|end| end.expect("each block starts the backward pass"))
            .collect()
    }

    /// The loans each holder may hold where each block starts, `None` for a
    /// block not reached, keeping only holders live at its predecessors'
    /// `ends`, for the reason the module doc gives. A parameter
    /// passed in memory has no store: its holders hold its loan from the
    /// start.
    pub(super) fn held_at_starts(&self, ends: &[Vec<Id<Holder>>]) -> Vec<Option<Held>> {
        let body = self.holders.body;
        let mut entry = Held::default();
        for position in 0..body.signature.parameters.len() {
            let slot = Id::from_index(position);
            if body.parameter_in_memory(slot).is_some() {
                for holder in holder_ids(self.holders.holders_of_slot(slot)) {
                    for loan in self.holders.parameter_loans(holder) {
                        entry.add(holder, loan);
                    }
                }
            }
        }
        dataflow(
            body.blocks.len(),
            [(Id::from_index(0), entry)],
            |block| body.blocks[block].terminator.targets(),
            |block, held| {
                for &id in &self.lines[block.index()] {
                    self.holders.step_held(held, id);
                }
                let live = &ends[block.index()];
                let is_live = |holder| live.binary_search(&holder).is_ok();
                self.holders.keep_used(held, is_live);
            },
            |a: &Held, b: &Held| Held {
                pairs: sorted_union(&a.pairs, &b.pairs),
            },
        )
    }
}

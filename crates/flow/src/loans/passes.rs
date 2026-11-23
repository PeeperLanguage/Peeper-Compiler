//! The two dataflow passes, liveness and held loans, over only the lines
//! that can give, use or break a loan.

use std::ops::Range;

use arena::Id;
use model::mir;
use model::mir::AccessKind;
use model::mir::InstructionKind;
use model::mir::Operand;
use model::mir::PlaceRef;
use model::mir::Root;
use model::mir::Step;

use crate::Bits;
use crate::dataflow;
use crate::loans::Holder;
use crate::loans::Holders;
use crate::loans::Loan;
use crate::loans::LoanSummary;
use crate::loans::Loans;
use crate::loans::ParameterHolder;
use crate::loans::ParameterLoan;
use crate::loans::holder_ids;
use crate::loans::holders::Borrowed;
use crate::loans::holders::Held;
use crate::loans::holders::Lent;
use crate::loans::places::known_until_through;
use crate::loans::places::names_exactly;
use crate::predecessors;

/// What is in `a` or `b`, both in order, in order and once each.
pub(super) fn sorted_union<T: Copy + Ord>(a: &[T], b: &[T]) -> Vec<T> {
    let mut union = a.to_vec();
    union.extend_from_slice(b);
    union.sort_unstable();
    union.dedup();
    union
}

/// Whether `place` goes through a shared pointer after the pointer it
/// starts from: the first `Through` of a slot's place, or its root's.
fn passes_shared_pointer(place: PlaceRef) -> bool {
    let after_first = match place.root {
        // The memory the root's pointer leads to, the caller's for `Result`.
        Root::At(_) | Root::Result => place.steps,
        Root::Slot(_) => {
            let Some(at) = place.steps.iter().position(Step::is_through) else {
                return false;
            };
            &place.steps[at + 1..]
        }
    };
    (after_first.iter()).any(|step| matches!(step, Step::Through { shared: true }))
}

/// The place and width `kind` writes when it stores a value that may hold
/// a loan (`holds_loans`) behind a pointer other than the result's, where
/// the loan check must follow the pointer to see who holds the loan.
pub(super) fn loan_stored_behind_pointer(
    kind: &InstructionKind,
    pointer_bytes: u64,
) -> Option<(PlaceRef<'_>, u64)> {
    let (place, width) = match kind {
        InstructionKind::Store {
            class,
            place,
            holds_loans: true,
            ..
        } => (place, class.bytes(pointer_bytes)),
        InstructionKind::Copy {
            to,
            size,
            holds_loans: true,
            ..
        } => (to, *size),
        _ => return None,
    };
    let place = place.as_place_ref();
    (place.is_behind_pointer() && place.root != Root::Result).then_some((place, width))
}

/// Where a write behind a pointer lands (`Holders::stored_through`).
pub(super) struct Reached {
    /// The holders here it may write: the pointer's own, which hold what it
    /// points to holds, and those of each variable it may point into.
    pub(super) holders: Vec<Range<usize>>,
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
            if let InstructionKind::Borrow { place, .. } = &body.instructions[borrow].kind
                && let Root::Slot(slot) = place.root
            {
                borrowed.set(slot);
            }
        }
        let matters = |id: Id<mir::Instruction>| {
            let kind = &body.instructions[id].kind;
            let gives_or_breaks = match kind {
                InstructionKind::Borrow { .. } | InstructionKind::Call { .. } => true,
                _ => {
                    let mut found = false;
                    kind.accesses(|access| {
                        let width = access.width(self.pointer_bytes);
                        found |= matches!(access.place.root, Root::Slot(slot) if borrowed.has(slot))
                            || (matches!(access.kind, AccessKind::Write)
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
    pub(super) fn step_held(&self, held: &mut Held, id: Id<mir::Instruction>) {
        let kind = &self.body.instructions[id].kind;
        let target = holder_ids(self.value_holders(id)).next();
        match kind {
            InstructionKind::Store {
                class,
                place,
                value,
                ..
            } => {
                let given = self.given_loans(*value);
                let width = class.bytes(self.pointer_bytes);
                let sources = [self.operand_holders(*value)];
                let place = place.as_place_ref();
                self.step_write(held, place, width, &sources, true, &given);
            }
            InstructionKind::Copy { to, from, size, .. } => {
                let (to, from) = (to.as_place_ref(), from.as_place_ref());
                if from.is_behind_pointer() {
                    let loans = self.read_loans(held, from, *size);
                    self.step_write(held, to, *size, &[], false, &loans);
                } else {
                    let sources = [self.place_holders(from, Some(*size))];
                    self.step_write(held, to, *size, &sources, names_exactly(from), &[]);
                }
            }
            InstructionKind::Load { class, place } if let Some(target) = target => {
                let width = class.bytes(self.pointer_bytes);
                held.set(target, &self.read_loans(held, place.as_place_ref(), width));
            }
            // What the place holds, or goes through, stays borrowed while
            // the new reference is in use. Past a shared pointer, what that
            // points to cannot change while anything else could reach it,
            // so the pointers before it need not stay borrowed: the new
            // reference needs only what they hold.
            InstructionKind::Borrow { place, size, .. } => {
                let place = place.as_place_ref();
                let mut loans = held.loans_of(self.place_holders(place, *size));
                if passes_shared_pointer(place) {
                    loans = self.pointee_loans(held, loans);
                }
                let holder = self.value_holder(id);
                held.set(holder, &loans);
                held.add(holder, self.loan(id));
            }
            InstructionKind::Call {
                callee,
                signature,
                arguments,
                result,
            } => {
                // What it returns holds what was passed before its stores.
                let summary = self.summary(callee);
                let returned = (result.is_some() || target.is_some())
                    .then(|| self.call_result_loans(held, summary, *signature, arguments));
                self.add_call_stores(held, summary, arguments);
                match (result, target, returned) {
                    (Some((place, size)), _, Some(loans)) => {
                        let place = place.as_place_ref();
                        self.step_write(held, place, *size, &[], false, &loans);
                    }
                    (None, Some(target), Some(loans)) => held.set(target, &loans),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// `held` after `width` bytes are written to `place` from the holders
    /// `sources`, each holder of the place given those of the source
    /// holder at its position when `paired`, else all their loans; and
    /// the loans `given` too: a parameter's, or what a call returns.
    ///
    /// When the place `names_exactly` its holders, as a variable or a field
    /// does, the write replaces what each held, and ends each loan of a
    /// place through them: a store to `r` repoints it, so `r.*` no longer
    /// names what a loan of it borrowed, and what it points into stays
    /// borrowed by the loans its reference took from `r`. An element only
    /// the program picks may be any of them, so each adds what the value
    /// holds, as a result kept in memory does.
    fn step_write(
        &self,
        held: &mut Held,
        place: PlaceRef,
        width: u64,
        sources: &[Range<usize>],
        paired: bool,
        given: &[Id<Loan>],
    ) {
        let all = || held.loans_of(sources.iter().cloned().flatten());
        let targets = match place.root {
            Root::Result => self.result_holders(),
            _ if place.is_behind_pointer() => {
                // What the pointer points to may be any of its borrowed
                // places, so each adds the stored loans; the caller adds
                // them to its own (`ParameterStore`).
                let (pointer, after) = self.written_through(place, width);
                let Some(reached) = self.stored_through(held, pointer, after, Some(width)) else {
                    return; // out of sight, reported (`store_errors`)
                };
                let mut loans = all();
                loans.extend_from_slice(given);
                self.add_stored(held, reached, &loans);
                return;
            }
            _ => self.place_holders(place, Some(width)),
        };
        if !names_exactly(place) {
            let loans = all();
            for holder in holder_ids(targets) {
                for &loan in loans.iter().chain(given) {
                    held.add(holder, loan);
                }
            }
            return;
        }
        let shared = (!paired).then(all);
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
        let Root::Slot(slot) = place.root else {
            unreachable!("a place named exactly is in a slot")
        };
        let written = self.first_level(place.steps, Some(width));
        let under_place = |&loan: &Id<Loan>| {
            let Lent::Borrow(borrowed) = self.lent(loan) else {
                unreachable!("a loan through a pointer is a borrow's")
            };
            let pointer = self.first_level(borrowed.place.steps, None).span();
            let written = written.span();
            known_until_through(borrowed.place.steps)
                && written.start <= pointer.start
                && pointer.end <= written.end
        };
        let ended: Vec<Id<Loan>> = (self.loans_through[slot.index()].iter())
            .copied()
            .filter(under_place)
            .collect();
        if !ended.is_empty() {
            held.pairs.retain(|pair| !ended.contains(&pair.1));
        }
    }

    /// The loans a value of `width` bytes read out of `place` holds: those
    /// of its holders, of any of several elements it may have come from;
    /// from behind a pointer, only what was stored there held
    /// (`pointee_loans`).
    pub(super) fn read_loans(&self, held: &Held, place: PlaceRef, width: u64) -> Vec<Id<Loan>> {
        let loans = held.loans_of(self.place_holders(place, Some(width)));
        if place.is_behind_pointer() {
            self.pointee_loans(held, loans)
        } else {
            loans
        }
    }

    /// The holders of the pointer a write of `width` bytes to `place`,
    /// behind it, goes through, and the steps after it.
    pub(super) fn written_through<'p>(
        &self,
        place: PlaceRef<'p>,
        width: u64,
    ) -> (Range<usize>, &'p [Step]) {
        let pointer = self.place_holders(place, Some(width));
        let after = if let Root::At(_) = place.root {
            place.steps
        } else {
            let at = (place.steps.iter().position(Step::is_through))
                .expect("a place behind a pointer in a slot goes through it");
            &place.steps[at + 1..]
        };
        (pointer, after)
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
    pub(super) fn stored_through(
        &self,
        held: &Held,
        pointer: Range<usize>,
        after: &[Step],
        width: Option<u64>,
    ) -> Option<Reached> {
        if after.iter().any(Step::is_through) {
            return None;
        }
        let loans = held.loans_of(pointer.clone());
        let mut reached = Reached {
            holders: vec![pointer],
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
                    let pointers = usize::from(matches!(borrowed.place.root, Root::At(_)))
                        + (borrowed.place.steps.iter())
                            .filter(|step| step.is_through())
                            .count();
                    if pointers != 1 || borrowed.place.root == Root::Result {
                        return None;
                    }
                }
                Lent::Borrow(borrowed) if reborrowed => {
                    reached
                        .holders
                        .push(self.place_holders(borrowed.place, borrowed.size));
                }
                Lent::Borrow(_) => {
                    let borrowed = self.borrowed_variable(loan)?;
                    let steps: Vec<Step> = (borrowed.place.steps.iter().chain(after))
                        .copied()
                        .collect();
                    let written = PlaceRef {
                        root: borrowed.place.root,
                        steps: &steps,
                    };
                    reached
                        .holders
                        .push(self.place_holders(written, width.or(borrowed.size)));
                }
            }
        }
        (reached.holders.len() > 1 || !reached.parameters.is_empty()).then_some(reached)
    }

    /// The place `loan` borrowed, when it is a borrow of a slot's own
    /// storage, not of memory behind a pointer.
    fn borrowed_variable(&self, loan: Id<Loan>) -> Option<Borrowed<'b>> {
        match self.lent(loan) {
            Lent::Borrow(borrowed) if !borrowed.place.is_behind_pointer() => Some(borrowed),
            _ => None,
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
                    Lent::Borrow(_) => self.borrowed_variable(other).is_some_and(|borrowed| {
                        let holders = self.place_holders(borrowed.place, borrowed.size);
                        held.loans_of(holders).contains(&loan)
                    }),
                }
        })
    }

    /// The summary of the function `callee` calls, when it has one.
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

    /// The loans a call with `arguments` lends as `parameter`.
    pub(super) fn passed_loans(
        &self,
        held: &Held,
        arguments: &[Operand],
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
        arguments: &[Operand],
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

    /// `held` after a call with `arguments` makes the stores its callee's
    /// `summary` names, each through the argument holder it names.
    fn add_call_stores(
        &self,
        held: &mut Held,
        summary: Option<&LoanSummary>,
        arguments: &[Operand],
    ) {
        for store in summary.map_or(&[][..], |summary| &summary.stores) {
            let pointer = self.argument_holder(arguments, store.into).index();
            let Some(reached) = self.stored_through(held, pointer..pointer + 1, &[], None) else {
                continue; // out of sight, reported (`store_errors`)
            };
            let loans = self.passed_loans(held, arguments, store.loan);
            self.add_stored(held, reached, &loans);
        }
    }

    /// `held` after `loans` are stored where `reached` says a write lands.
    fn add_stored(&self, held: &mut Held, reached: Reached, loans: &[Id<Loan>]) {
        let pointees = (reached.parameters.iter()).map(|&of| self.pointee_holder(of).index());
        let holders =
            (reached.holders.into_iter().flat_map(holder_ids)).chain(pointees.map(Id::from_index));
        for holder in holders {
            for &loan in loans {
                held.add(holder, loan);
            }
        }
    }

    /// The loans a store of `value` gives besides its holders': for a
    /// parameter in a register, whose one holder is its slot's, its own.
    pub(super) fn given_loans(&self, value: Operand) -> Vec<Id<Loan>> {
        match value {
            Operand::Parameter(index) => holder_ids(self.holders_at(index as usize))
                .flat_map(|holder| self.parameter_loans(holder))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Keeps in `held` only the loans of holders `is_live` says are used
    /// again, and of the holders of each variable a kept loan borrowed: a
    /// pointer to a variable reads what its holders hold (`pointee_loans`)
    /// however long ago they were last used.
    pub(super) fn keep_used(&self, held: &mut Held, is_live: impl Fn(Id<Holder>) -> bool) {
        let slot_count = self.body.slots.len();
        let slot_holders_end = self.holder_starts[slot_count];
        let slot_of = |holder: Id<Holder>| {
            (holder.index() < slot_holders_end).then(|| {
                let after = self
                    .holder_starts
                    .partition_point(|&start| start <= holder.index());
                after - 1
            })
        };
        let mut pointed: Bits<mir::Slot> = Bits::new(slot_count);
        let mut pending: Vec<Id<Holder>> = (held.pairs.iter())
            .map(|pair| pair.0)
            .filter(|&holder| is_live(holder))
            .collect();
        pending.dedup();
        while let Some(holder) = pending.pop() {
            for loan in held.loans(holder) {
                let Some(borrowed) = self.borrowed_variable(loan) else {
                    continue;
                };
                let Root::Slot(slot) = borrowed.place.root else {
                    unreachable!("a borrowed variable is a slot's")
                };
                if !pointed.has(slot) {
                    pointed.set(slot);
                    let slot_holders =
                        self.holder_starts[slot.index()]..self.holder_starts[slot.index() + 1];
                    pending.extend(holder_ids(slot_holders));
                }
            }
        }
        // What a parameter's pointee holds is read through any pointer to
        // it, and there are few: they are all kept.
        let pointees_start = self
            .holders_at(slot_count + self.body.instructions.len() + 1)
            .start;
        held.pairs.retain(|pair| {
            is_live(pair.0)
                || pair.0.index() >= pointees_start
                || slot_of(pair.0).is_some_and(|slot| pointed.has(Id::from_index(slot)))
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
    pub(super) fn live_at_ends(&self) -> Vec<Option<Vec<Id<Holder>>>> {
        let body = self.holders.body;
        let predecessors = predecessors(body);
        dataflow(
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
        )
    }

    /// The loans each holder may hold where each block starts, `None` for a
    /// block not reached, keeping only holders live at its predecessors'
    /// `ends`, for the reason the module doc gives. A parameter
    /// passed in memory has no store: its holders hold its loan from the
    /// start.
    pub(super) fn held_at_starts(&self, ends: &[Option<Vec<Id<Holder>>>]) -> Vec<Option<Held>> {
        let body = self.holders.body;
        let mut entry = Held::default();
        for position in 0..body.signature.parameters.len() {
            let slot = Id::from_index(position);
            if body.parameter_in_memory(slot).is_some() {
                let all = 0..u64::MAX;
                for holder in holder_ids(self.holders.slot_holders(slot, &all)) {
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
                let Some(live) = &ends[block.index()] else {
                    unreachable!("each block starts the backward pass")
                };
                let is_live = |holder| live.binary_search(&holder).is_ok();
                self.holders.keep_used(held, is_live);
            },
            |a: &Held, b: &Held| Held {
                pairs: sorted_union(&a.pairs, &b.pairs),
            },
        )
    }
}

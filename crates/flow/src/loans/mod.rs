//! The loan check: a place used in a way that a reference to it forbids
//! while that reference is still in use, or a variable whose scope ends
//! while a reference to it is still in use (T0037), and a returned
//! reference to a local (T0036) or to a parameter its `in` does not name
//! (T0016).
//!
//! A loan is one `Borrow`. A holder is a pointer that may hold loans: one of
//! a slot's `holders` (a reference, slice or interface in a variable or
//! temporary, on its own or in a field, however deep), or the value of an
//! instruction that gives a pointer. So each field of a struct keeps its own
//! loans. Liveness is by holder too: reading `p.second` uses only the holders
//! of `p.second`, so what `p.first` points at may change meanwhile, and a
//! whole use of `p` uses them all. A loan is in use after a point when some
//! holder that holds it is used again later, so a borrow lasts until the
//! last use of the reference, not to its block's end.
//!
//! A place is byte ranges, one per level: in its slot, then in what each
//! pointer it goes through points to. The holders of a place are those whose
//! offset is in its first range. An index only the program knows may be any
//! element, so its range covers all of them.
//!
//! Two dataflow passes, then one walk, each over only the instructions that
//! can give, use or break a loan:
//!
//! 1. Backward: the holders used again later (liveness).
//! 2. Forward: the loans each holder may hold. A `Borrow` holds its own
//!    loan and, when it goes through a reference (`&mut r.*`), the loans of
//!    `r`, so what `r` refers to stays borrowed while the new reference is in
//!    use; borrowing a struct holds the loans of the holders in the place
//!    too, so what a reference to it reads out still counts them. Copying a
//!    reference copies its loans; a write to the bytes of exactly known
//!    holders replaces them and ends each loan of a place through them,
//!    which now names what the new reference points to. A write behind a
//!    reference adds its loans to the reference and to the places it
//!    borrowed; one behind a parameter's reference goes in the summary
//!    (`ParameterStore`), for the callers to add, unless it holds a loan of
//!    the function's own storage (T0036) or of what that reference points
//!    to (T0007); one whose reference may point where neither is, deeper
//!    than that, is refused (T0043): the loan would outlive what it borrows
//!    unseen.
//!    Each block passes on only the loans of holders live at its end, and
//!    of the holders of a variable one of those borrowed, which a pointer
//!    to it may read (`Holders::keep_used`): a
//!    loan is read only through a holder that is used, so no error can need
//!    another dead holder's, and what is carried follows the references in
//!    use, not every reference the function ever made.
//! 3. Each access, checked against the loans of the holders in use after it.
//!
//! A shared loan forbids changing, moving, ending and `&mut` borrowing its
//! place; a `&mut` loan forbids every access. Places conflict when their
//! ranges meet at each level both reach (`p` and `p.x`, not `p.x` and
//! `p.y`). Changing a variable or ending its scope only touches its own
//! storage, so a loan reached through the reference stored there is not
//! broken.
//!
//! A `&mut` borrow used only as a call argument is reserved until the call
//! (two-phase): until then it acts as a shared loan, so the other arguments
//! may read the place (`update(&mut x, read(&x))`). When the call starts it
//! takes hold, and a reference to the place still in use then, the call's
//! other arguments included, is an error (`both(&mut x, &x)`). An argument
//! passed in memory is a temporary copy, so a borrow stored there and used
//! only by the call is reserved too.
//!
//! Each holder a call returns holds all the loans of the arguments its
//! function's origins name (`in`), so they stay borrowed while it is in use;
//! a `&mut` argument a call keeps past its end, in what it returns or
//! stores (`Holders::kept_holders`), is never reserved.
//! Each holder of a parameter holds two parameter loans, numbered after the
//! borrows, for what the caller lent (`ParameterLoan`): what it passed, and
//! what that points to holds; they conflict with nothing here. A returned
//! value may hold only the parameter loans of the parameters the origins
//! name, and no loan of the function's own storage (T0036). Which ones it
//! holds is the function's summary (`LoanSummary`), and a call of a function
//! with one needs only those of its arguments; one whose summary stores
//! through a parameter adds the stored loans to what the argument points to,
//! as a store there does. A result kept in memory is one holder, which each
//! write to it adds to.

mod callees;
mod errors;
mod holders;
mod passes;
mod places;
mod two_phase;

use std::ops::Range;
use std::sync::Arc;

use arena::Id;
use diagnostics::Diagnostic;
use model::DeclarationCopy;
use model::mir;
use model::mir::Class;
use model::mir::InstructionKind;
use model::mir::Operand;
use model::mir::Passing;
use model::mir::Root;
use model::mir::Step;
use rustc_hash::FxHashMap;
use source::SourceFile;

use crate::Bits;
use crate::loans::holders::Lent;
use crate::loans::two_phase::Reservation;

/// A pointer that may hold loans: each slot's holders in slot order, then
/// one for each `Borrow`, `Load` or `Call` giving a pointer, then one for a
/// result kept in memory, then, for each holder of a parameter, one for
/// what stores through it put where it points (`Holders::pointee_holder`).
/// Only named by `Id<Holder>`.
enum Holder {}

/// One `Borrow`, numbered from 0 in instruction order, then two parameter
/// loans for each holder of a parameter (`ParameterLoan`). Only named by
/// `Id<Loan>`.
enum Loan {}

/// The `holder`th reference, slice or interface of the parameter at
/// `position`, counting each in it in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParameterHolder {
    pub position: u32,
    pub holder: u32,
}

/// What a caller lends a function through one of its parameters: what it
/// passed in the parameter holder `of`, or, when `pointee`, only what that
/// one points to holds. A value read out of what a reference points to
/// needs only the second, so the reference itself may change meanwhile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParameterLoan {
    pub of: ParameterHolder,
    pub pointee: bool,
}

/// A store a function makes through a parameter: what the parameter holder
/// `into` points to may hold `loan` once it returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParameterStore {
    pub into: ParameterHolder,
    pub loan: ParameterLoan,
}

/// What a function does with the loans its callers pass, found from its
/// body, so a call needs no more of them than the body does.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct LoanSummary {
    /// The parameter loans its result may hold, in order. Its origins
    /// (`in`) name the parameters they may come from; this is narrower.
    pub result: Box<[ParameterLoan]>,
    /// The stores it makes through its parameters, in order.
    pub stores: Box<[ParameterStore]>,
}

impl LoanSummary {
    /// What either `self` or `other` says, in order.
    pub fn union(&self, other: &LoanSummary) -> LoanSummary {
        LoanSummary {
            result: passes::sorted_union(&self.result, &other.result).into(),
            stores: passes::sorted_union(&self.stores, &other.stores).into(),
        }
    }
}

/// What the loan check of a body knows of a function it calls or names.
pub enum CalleeLoans<'b> {
    /// What its body does with the loans it is lent.
    Summary(&'b LoanSummary),
    /// Only its signature, as no summary will come: a call of it lends what
    /// its origins name and stores nothing.
    Signature,
    /// It has a body not loan-checked yet, which the caller waits for.
    Unchecked,
}

/// Reports what the loan check finds in `body`, for a machine whose
/// pointers are `pointer_bytes` wide, and gives its summary, by what
/// `callee_loans` says of each function it calls or names; `None`, with
/// nothing reported, when one is `Unchecked`: it waits to be checked with
/// that body (`report_waiting_loan_errors`).
pub fn report_loan_errors<'b>(
    body: &mir::Body,
    pointer_bytes: u64,
    callee_loans: &dyn Fn(DeclarationCopy) -> CalleeLoans<'b>,
    file: &Arc<SourceFile>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<LoanSummary> {
    let unchecked = |callee| matches!(callee_loans(callee), CalleeLoans::Unchecked);
    if body.named_functions().any(unchecked) {
        return None;
    }
    let summary_of = |callee| match callee_loans(callee) {
        CalleeLoans::Summary(summary) => Some(summary),
        CalleeLoans::Signature | CalleeLoans::Unchecked => None,
    };
    let summary = report_body_loan_errors(body, pointer_bytes, &summary_of, file, diagnostics);
    Some(summary)
}

/// What the loan check finds in each of `bodies`, which waited for each
/// other (`report_loan_errors`), for a machine whose pointers are
/// `pointer_bytes` wide, with its summary, in order. A call of one of
/// `bodies` reads that one's summary, found first; of any other function,
/// what `summary_of` gives: at a module's end each is checked or never
/// will be, so `None` is for one known by its signature only. Each body's
/// diagnostics are in the file `file_of` gives. Bodies that call each
/// other start from summaries that hold and store nothing and are checked
/// again until none changes, what each finds then being what it does: each
/// check keeps what the earlier ones found, so the summaries only grow and
/// the checks end.
pub fn report_waiting_loan_errors<'b>(
    bodies: &'b [(DeclarationCopy, mir::Body)],
    pointer_bytes: u64,
    summary_of: &dyn Fn(DeclarationCopy) -> Option<&'b LoanSummary>,
    file_of: &dyn Fn(DeclarationCopy) -> &'b Arc<SourceFile>,
) -> Vec<(LoanSummary, Vec<Diagnostic>)> {
    let index_of: FxHashMap<DeclarationCopy, usize> = (bodies.iter().enumerate())
        .map(|(index, (copy, _))| (*copy, index))
        .collect();
    let callees: Vec<Vec<usize>> = (bodies.iter())
        .map(|(_, body)| {
            (body.named_functions())
                .filter_map(|callee| index_of.get(&callee).copied())
                .collect()
        })
        .collect();
    let mut summaries: Vec<Option<LoanSummary>> = vec![None; bodies.len()];
    let mut found = vec![Vec::new(); bodies.len()];
    for group in callees::callee_groups(&callees) {
        let cyclic = group.len() > 1 || callees[group[0]].contains(&group[0]);
        if cyclic {
            for &index in &group {
                summaries[index] = Some(LoanSummary::default());
            }
        }
        loop {
            let mut changed = false;
            for &index in &group {
                let (copy, body) = &bodies[index];
                let summary_of = |callee: DeclarationCopy| match index_of.get(&callee) {
                    Some(&callee) => summaries[callee].as_ref(),
                    None => summary_of(callee),
                };
                let mut diagnostics = Vec::new();
                let file = file_of(*copy);
                let mut summary = report_body_loan_errors(
                    body,
                    pointer_bytes,
                    &summary_of,
                    file,
                    &mut diagnostics,
                );
                if let Some(earlier) = &summaries[index] {
                    summary = summary.union(earlier);
                }
                changed |= summaries[index].as_ref() != Some(&summary);
                summaries[index] = Some(summary);
                found[index] = diagnostics;
            }
            if !cyclic || !changed {
                break;
            }
        }
    }
    (summaries.into_iter())
        .map(|summary| summary.expect("each body is in a group"))
        .zip(found)
        .collect()
}

/// Reports each access that a reference still in use forbids, once per
/// loan, in `body`, for a machine whose pointers are `pointer_bytes` wide,
/// and gives its summary. A call of a function `summary_of` gives a
/// summary for needs only what that says; of any other, every loan of the
/// arguments its origins name. A body with no `Borrow`, no result that
/// holds a loan and no store behind a pointer has no loan to break and is
/// not walked.
fn report_body_loan_errors<'b>(
    body: &'b mir::Body,
    pointer_bytes: u64,
    summary_of: &'b dyn Fn(DeclarationCopy) -> Option<&'b LoanSummary>,
    file: &Arc<SourceFile>,
    diagnostics: &mut Vec<Diagnostic>,
) -> LoanSummary {
    let borrows: Vec<Id<mir::Instruction>> = (body.instructions.ids())
        .filter(|&id| matches!(body.instructions[id].kind, InstructionKind::Borrow { .. }))
        .collect();
    // A value stored behind a pointer may hold a parameter's loan, with no
    // borrow here (`store_errors`).
    let stores_behind_pointer = (body.instructions.ids()).any(|id| {
        let kind = &body.instructions[id].kind;
        passes::loan_stored_behind_pointer(kind, pointer_bytes).is_some()
    });
    // A call that stores through an argument adds loans as a store does.
    let calls_storing = (body.instructions.ids()).any(|id| match &body.instructions[id].kind {
        InstructionKind::Call {
            callee: mir::Callee::Function(function),
            ..
        } => summary_of(*function).is_some_and(|summary| !summary.stores.is_empty()),
        _ => false,
    });
    errors::function_value_errors(body, summary_of, file, diagnostics);
    if borrows.is_empty() && body.returned.is_none() && !stores_behind_pointer && !calls_storing {
        return LoanSummary::default();
    }
    let mut holder_count = 0;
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
    holder_count += holder_starts[body.signature.parameters.len()];
    holder_starts.push(holder_count);
    let mut loans_through = vec![Vec::new(); body.slots.len()];
    for (index, &borrow) in borrows.iter().enumerate() {
        if let InstructionKind::Borrow { place, .. } = &body.instructions[borrow].kind
            && let Root::Slot(slot) = place.root
            && place.steps.iter().any(Step::is_through)
        {
            loans_through[slot.index()].push(Id::from_index(index));
        }
    }
    let holders = Holders {
        body,
        pointer_bytes,
        summary_of,
        borrows,
        holder_starts,
        loans_through,
    };
    let loans = Loans {
        reserved: holders.reserved_loans(),
        lines: holders.lines_that_matter(),
        holders,
    };
    loans.report(file, diagnostics)
}

fn holder_ids(range: Range<usize>) -> impl Iterator<Item = Id<Holder>> {
    range.map(Id::from_index)
}

/// One function's loans and holders, and what each line does to them.
struct Holders<'b> {
    body: &'b mir::Body,
    pointer_bytes: u64,
    summary_of: &'b dyn Fn(DeclarationCopy) -> Option<&'b LoanSummary>,
    borrows: Vec<Id<mir::Instruction>>, // each `Borrow` loan's instruction
    /// Where the holders of each slot, then of each instruction's value,
    /// then of a result kept in memory, then of what each parameter holder
    /// points to start; last, how many there are.
    holder_starts: Vec<usize>,
    /// By slot, the loans of places through a pointer in it (`&mut r.*`),
    /// which a write to that pointer ends.
    loans_through: Vec<Vec<Id<Loan>>>,
}

/// The loan check of one function: its holders, and what the walks need
/// found from them first.
struct Loans<'b> {
    holders: Holders<'b>,
    /// By loan, the call a `&mut` loan is reserved until (two-phase).
    reserved: Vec<Option<Reservation>>,
    /// By block, the lines that can give, use or break a loan, in order:
    /// what every walk walks (`lines_that_matter`).
    lines: Vec<Box<[Id<mir::Instruction>]>>,
}

impl<'b> Loans<'b> {
    fn report(&self, file: &Arc<SourceFile>, diagnostics: &mut Vec<Diagnostic>) -> LoanSummary {
        let body = self.holders.body;
        let ends = self.live_at_ends();
        let starts = self.held_at_starts(&ends);
        // The borrows, then one parameter loan per parameter: those a
        // conflict was reported for, and those a `return` was.
        let mut reported = Bits::new(self.holders.loan_count());
        let mut reported_returns = Bits::new(self.holders.loan_count());
        let mut errors = Vec::new();
        let mut result = Vec::new(); // the parameter loans returned
        let mut stores = Vec::new(); // the stores through parameters
        // Every `return` first, so a local whose reference is returned is
        // reported as that, not also as gone at its end, whatever the order
        // of the blocks (`broken_loan`).
        for (block, start) in body.blocks.ids().zip(&starts) {
            let (Some(held), Some((returned, span))) =
                (start, self.holders.returned_holders(block))
            else {
                continue;
            };
            let mut at_return = held.clone();
            for &id in &self.lines[block.index()] {
                self.holders.step_held(&mut at_return, id);
            }
            let loans = at_return.loans_of(returned);
            self.return_errors(span, &loans, &mut reported_returns, file, &mut errors);
            result.extend(
                loans
                    .iter()
                    .filter_map(|&loan| match self.holders.lent(loan) {
                        Lent::Parameter(parameter) => Some(parameter),
                        Lent::Borrow(_) => None,
                    }),
            );
        }
        result.sort_unstable();
        result.dedup();
        // The reserved loans by the call they wait for, so each call finds
        // its own without a walk over every borrow.
        let mut reservations: Vec<(Id<mir::Instruction>, Id<Loan>)> = (self.reserved.iter())
            .enumerate()
            .filter_map(|(loan, reservation)| {
                Some((reservation.as_ref()?.call, Id::from_index(loan)))
            })
            .collect();
        reservations.sort_unstable();
        for ((block, start), end) in body.blocks.ids().zip(starts).zip(ends) {
            let Some(mut held) = start else {
                continue; // not reached
            };
            let ids = &self.lines[block.index()];
            // The holders used later: walked back to the block's start once,
            // keeping only the holders each instruction flips, so the walk
            // forward toggles them back in order. A set kept per instruction
            // would grow with the block's length times its holders.
            let mut live = self.holders.live_set(end.as_deref().unwrap_or_default());
            let mut flips = Vec::new(); // (position, holder), the last first
            let walked = ids.iter().enumerate();
            for (position, &id) in walked.clone().rev() {
                self.holders
                    .step_live(&mut live, id, |holder| flips.push((position, holder)));
            }
            for (position, &id) in walked {
                // `live` is before `id` here, when a call's reserved arguments
                // take hold. A call's only access is the write of a result in
                // memory, to a new place no loan reaches (`lower_into`), so an
                // instruction has at most one of the two errors.
                let first = reservations.partition_point(|&(call, _)| call < id);
                let end = reservations.partition_point(|&(call, _)| call <= id);
                let waiting = reservations[first..end].iter().map(|&(_, loan)| loan);
                let error = self.activation_error(waiting, &held, &live, &mut reported, file);
                while let Some(&(at, holder)) = flips.last()
                    && at == position
                {
                    live.toggle(holder);
                    flips.pop();
                }
                let error = error.or_else(|| {
                    let defined = self.holders.defines(id);
                    let mut accesses = self.accesses(id);
                    if let Some(moved) = self.move_of_read(id, &ids[position + 1..]) {
                        accesses[0] = Some(moved);
                    }
                    (accesses.into_iter().flatten()).find_map(|access| {
                        // A place ending under a returned reference is the
                        // `return`'s one mistake, already reported.
                        let skip = |holder: Id<Holder>, loan| {
                            defined.contains(&holder.index())
                                || (access.ends && reported_returns.has(loan))
                        };
                        self.broken_loan(&access, &held, &live, &skip, &mut reported, file)
                    })
                });
                if let Some((holder, error)) = error {
                    let error = self.label_later_use(error, holder, block, position, file);
                    errors.push((body.instructions.span(id).start, error));
                }
                self.store_errors(&held, id, file, &mut errors, &mut stores);
                self.holders.step_held(&mut held, id);
                // Only live holders are kept, as at a block's end.
                self.holders.keep_used(&mut held, |holder| live.has(holder));
            }
        }
        errors.sort_by_key(|&(start, _)| start);
        diagnostics.extend(errors.into_iter().map(|(_, error)| error));
        stores.sort_unstable();
        stores.dedup();
        LoanSummary {
            result: result.into(),
            stores: stores.into(),
        }
    }
}

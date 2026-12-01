# The `flow` crate

> The crates have moved since this was written: the phases are now
> `crates/syntax/*` (the tree crate is `tree`), `crates/check`,
> `crates/model`, `crates/lower`, `crates/flow` and `crates/eval`.

The path checks: errors that depend on which routes execution can take
through one function. Source: `crates/flow/src/`: `lib.rs` (the
shared engine), `missing_return.rs`, `unreachable.rs`, `variable_state.rs`,
and `loans/` (`mod.rs`, `places.rs`, `holders.rs`, `two_phase.rs`,
`passes.rs`, `errors.rs`, `callees.rs`). Each check reads one function's
`mir::Body` and pushes `Diagnostic`s; the loan check also reads the
summaries of the functions it calls and gives the function's own
(`LoanSummary`).

## 1. Who calls it, what it gives

The checker runs the four checks on each function's MIR
(`lower_function` in `crates/check/src/functions/bodies.rs`; the loan
check from `check_loans` there, and `finish_loan_checks` at a module's end).

```mermaid
flowchart LR
    subgraph check["check crate: functions/bodies.rs"]
        lower["lower::lower_function → mir::Body"]
    end
    lower --> VS["variable_state::report_variable_state_errors<br/>(body, file, diagnostics)<br/>T0039 T0034 T0035 T0007"]
    lower --> LO["loans::report_loan_errors<br/>(body, pointer_bytes, callee_loans, file, diagnostics)<br/>T0037 T0036 T0016 T0007 T0043"]
    lower --> UR["unreachable::warn_unreachable_code<br/>(body, file, diagnostics)<br/>W0001"]
    lower --> MR["missing_return::report_missing_return<br/>(body, file, result_text, diagnostics)<br/>T0017, last: points at the closing brace"]

    subgraph shared["lib.rs: shared by the checks"]
        DF["dataflow&lt;B, F, E&gt;<br/>(blocks, seeds, edges, run, join) → Vec&lt;Option&lt;F&gt;&gt;"]
        PR["predecessors(body) → Vec&lt;Vec&lt;Id&lt;Block&gt;&gt;&gt;"]
        BI["Bits&lt;T&gt;"]
    end
    VS --> DF & PR & BI
    LO --> DF & PR & BI
    MR --> PR
    VS & LO & UR & MR --> D[("Vec&lt;Diagnostic&gt;")]
```

## 2. `lib.rs`, `missing_return.rs`, `unreachable.rs`: the engine and the two small checks

```mermaid
classDiagram
    class Bits~T~ {
        words: Vec~u64~
        kind: PhantomData~fn() -> T~
        new(count) Bits~T~
        set(id)
        clear(id)
        toggle(id)
        has(id) bool
        ids() Iterator~Id~T~~
        combine(other, op: fn(u64, u64) -> u64) Bits~T~
    }
    note for Bits~T~ "One bit per Id~T~. Clone and PartialEq are written\nby hand, so T needs neither (T is an empty enum)."
```

```mermaid
flowchart TD
    MR["report_missing_return<br/>signature.result is none? → stop"] --> F1["find the block ending in<br/>Terminator::FallOff(span)"]
    F1 --> R["body.reachable() → Vec&lt;bool&gt;<br/>(on mir::Body, shared with LLVM)"]
    F1 -->|end block reachable| MC["missing_return_causes(body, end, reachable)<br/>→ Vec&lt;(Span, &str)&gt;"]
    MC --> PR["predecessors(body)"]
    MC -->|walks back through empty blocks;<br/>labels each Branch side| OUT["one T0017 error,<br/>at most SHOWN_CAUSES = 3 labels"]

    UR["warn_unreachable_code"] --> R
    UR --> W["one W0001 per unreached run of code"]
```

`dataflow` is the engine behind both big checks. It takes:

- `seeds`: the first blocks and their facts;
- `edges`: the blocks that come next;
- `run`: how one block changes the facts;
- `join`: how facts merge where paths meet.

It repeats until nothing changes, so loops work too. Forward, the edges are
`Terminator::targets`; backward, they are `predecessors`.

## 3. `variable_state.rs`: unset, moved, assigned twice

```mermaid
classDiagram
    class Tracked {
        <<empty enum>>
        only named as Id~Tracked~
    }
    class Facts {
        always: Bits~Tracked~
        maybe: Bits~Tracked~
        moved: Bits~Tracked~
        new(count) Facts
        declare(followed, set: bool)
        step(body, kind: &InstructionKind, tracked)
        join(other) Facts
    }
    Facts --> Bits : 3 sets
    Facts ..> AccessKind : step matches Write / Move / End
    Facts ..> PlaceRef : access.place.whole_slot()
    note for Facts "always: set on every path (joined with and)\nmaybe: set on some path (or)\nmoved: moved on some path, not set since (or)"
```

```mermaid
flowchart TD
    REP["report_variable_state_errors(body, file, diagnostics)"] --> TS["tracked_slots(body)<br/>→ (Vec&lt;Option&lt;Id&lt;Tracked&gt;&gt;&gt;, count)<br/>only slots with a `let` without value, or a Move"]
    TS -->|count == 0| STOP[not walked]
    TS --> DF["dataflow forward from the entry<br/>seed: Facts::new<br/>run: Facts::step per line<br/>join: Facts::join"]
    DF --> WALK["walk each block again from its start Facts;<br/>each line: kind.accesses(...)"]
    WALK -->|move of a part of a place| PM["partial_move(file, span, place: PlaceRef, lent_again)<br/>uses part_and_holder(place) → [&str; 2]"]
    WALK -->|whole write, maybe already set, no mut| SA["second_assignment(body, file, slot, span, set)<br/>T0007"]
    WALK -->|use, maybe moved| MS["move_sites(body, slot, block, position) → Vec&lt;Span&gt;<br/>searched back only when there is an error"]
    MS --> MU["moved_use(...)<br/>T0034"]
    WALK -->|use, maybe unset| UU["unset_use(...)<br/>T0039"]
    WALK --> STEP["Facts::step, then the next line"]
```

## 4. `loans/`: the types

A loan is one `Borrow`, then two for each holder of a parameter: what the
caller passed in it, and what that points to holds (`ParameterLoan`). A
holder is a pointer that may hold loans: each slot's holders, then one per
instruction giving a pointer, then one for a result kept in memory, then one
per parameter holder for what stores through it put where it points.
`holders.rs` alone reads where each section starts; the other files ask
its lookups (`holder_of`, `holders_of_slot`, `value_holders`, ...).

The check of one body gives its `LoanSummary`: which parameter loans its
result may hold (`result`) and the stores it makes through its parameters
(`stores`). A caller asks the checker what it knows of each callee
(`CalleeLoans`: a summary, the signature only, or not checked yet); a body
that calls one not checked yet waits, and the waiting bodies of a module are
checked together at its end, callees first (`report_waiting_loan_errors`,
`callee_groups`).

Which file holds what. `Loans` is defined in `mod.rs`, `Holders` in
`holders.rs`; each file adds the methods of its job in its own `impl` block.

| File | Holds |
| --- | --- |
| `mod.rs` | `Holder`, `Loan`, `ParameterHolder`, `ParameterLoan`, `ParameterStore`, `LoanSummary`, `CalleeLoans`, `report_loan_errors`, `report_waiting_loan_errors`, `report_body_loan_errors`, `holder_ids`, `Loans` and its walk `Loans::report` |
| `callees.rs` | `callee_groups`: the waiting bodies that call each other, callees first |
| `places.rs` | `Bytes`, `Holders::levels`, `Holders::first_level`, `known_until_through`, `exactly_named_slot`, the `Bytes` tests |
| `holders.rs` | `Holders`, its numbering (`Holders::new`, `holder_of`, `holders_of_slot` ... `lent`, `borrowed`), `summary`, `argument_holder`, `kept_holders` (which argument loans a call keeps), `uses`, `defines`, `Held`, `Lent`, `Borrowed` |
| `two_phase.rs` | `Reservation`, `Holders::reserved_loans` |
| `passes.rs` | `sorted_union`, `lines_that_matter`, `stores_behind_pointers` (each store an instruction makes behind a pointer, its own or its callee's), `stored_through`, `step_held`, `step_write`, `keep_used`, `step_live`, `Loans::live_at_ends`, `Loans::held_at_starts` |
| `errors.rs` | `function_value_errors`, `Access`, `accesses`, `broken_loan`, `move_of_read`, `activation_error`, `return_errors`, `check_stores`, `label_later_use`, `slot_name` |

```mermaid
classDiagram
    class Holders {
        body: &mir::Body
        pointer_bytes: u64
        summary_of: callee → Option~&LoanSummary~
        borrows: Vec~Id~Instruction~~
        holder_starts: Vec~usize~ (read only in holders.rs)
        borrows_through: Vec~Vec~Id~Instruction~~~
    }
    class Loans {
        holders: Holders
        reserved: Vec~Option~Reservation~~
        lines: Vec~Box~[Id~Instruction~]~~
    }
    class Held {
        pairs: Vec~(Id~Holder~, Id~Loan~)~
    }
    class Lent {
        <<enum>>
        Borrow(Borrowed)
        Parameter(ParameterLoan)
    }
    class Borrowed {
        instruction: Id~Instruction~
        place: PlaceRef
        size: Option~u64~
        mutable: bool
        words: &LoanWords
        own_slot() Option~Id~Slot~~
    }
    class HolderOf {
        <<enum>>
        Slot(slot, index)
        Value(Id~Instruction~)
        Result
        Pointee
    }
    class StoreBehindPointer {
        reached: Option~Reached~
        loans: Vec~Id~Loan~~
    }
    class Reached {
        pointer: Range~usize~
        variables: Vec~Range~usize~~
        parameters: Vec~ParameterHolder~
    }
    class LoanSummary {
        result: Box~[ParameterLoan]~
        stores: Box~[ParameterStore]~
    }
    class Reservation {
        call: Id~Instruction~
        carrier: Option~Id~Holder~~
    }

    Loans *-- Holders
    Loans o-- Reservation
    Holders ..> Held : steps change it
    Holders ..> Lent : lent(loan)
    Holders ..> HolderOf : holder_of(holder)
    Lent *-- Borrowed
    Holders ..> StoreBehindPointer : stores_behind_pointers(held, id)
    StoreBehindPointer *-- Reached
    Loans ..> LoanSummary : report gives it
```

## 5. `loans/`: how one check runs

```mermaid
flowchart TD
    RLE["report_loan_errors(body, pointer_bytes, callee_loans, file, diagnostics)<br/>None when a callee is not checked yet: the body waits"] --> RB
    RWE["report_waiting_loan_errors(bodies, ...)<br/>callee_groups, callees first; a group that calls itself repeats until its summaries stop changing"] --> RB
    RB["report_body_loan_errors<br/>finds borrows; function_value_errors"] -->|no Borrow, no result holding a loan, no store behind a pointer| STOP[empty summary]
    RB --> H["Holders::new: numbers holders and loans"]
    H --> RES["reserved_loans()<br/>which &mut loans wait for a call (two-phase)"]
    H --> LTM["lines_that_matter()<br/>per block: only lines that give, use or break a loan"]
    RES & LTM --> L["Loans { holders, reserved, lines }"]
    L --> REP["Loans::report → LoanSummary"]

    REP --> P1["1. live_at_ends()<br/>backward: which holders are used later (step_live)"]
    REP --> P2["2. held_at_starts(ends)<br/>forward: which loans each holder holds (step_held)"]
    REP --> P3["3. each return: return_errors (T0036, T0016) and the summary's result"]
    REP --> P4["4. walk each block's lines"]

    P4 --> ACT["activation_error: a reserved &mut taking hold at its call"]
    P4 --> ACC["accesses(id) → broken_loan (T0037), move_of_read"]
    P4 --> CS["check_stores (T0036, T0007, T0043) and the summary's stores"]
    P4 --> SH["step_held, then keep_used"]
    ACC & ACT --> LLU["label_later_use: where the broken loan's holder is next used"]
    CS --> SBP["stores_behind_pointers: a store's or a callee's stores, stored_through"]
    SH --> SBP
```

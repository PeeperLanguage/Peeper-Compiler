# Agent checklist

Every agent working in this repository goes through this list. Each line is a
mistake agents keep making. The full rules are in [RULES.md](./RULES.md)
(code), [AGENTS.md](./AGENTS.md) (workflow) and [rust-style.md](./rust-style.md)
(Rust). If a box cannot be ticked, stop and tell the owner why.

## Before doing anything

- [ ] The owner gave a plain instruction to act: do, add, fix, go, yes. A
      question, a remark, a view, or picking one of my options is not one:
      answer, propose, and wait.
- [ ] "Explain first" means: restate what I understood, then stop.
- [ ] I do exactly what was named: the same lines, repo and piece. If it cannot
      work, I give one reason and one fix, not a list of options.
- [ ] A plan file, TODO or old doc is not a request. I check that a listed item
      is still wanted before I build on it.
- [ ] I am on the right branch: `feature/<name>` or `fix/<name>` here, main or
      master in side repos. No worktree and no files in `/tmp` unless asked.
- [ ] I read RULES.md, AGENTS.md and rust-style.md in this session.

## Before designing

- [ ] I can show a real Peeper program that needs this. If none exists, I say
      so and stop.
- [ ] I named the one owner of each decision this touches: the crate and
      function that decides it. Nothing else decides it again.
- [ ] Features compose: making this work with an existing feature needs no code
      that names both. If it does, the design is wrong. I report the flaw and
      its fix; I do not add a case for the pair.
- [ ] A new type answers questions about itself only: its parts, how it is
      held, whether it borrows, whether it copies, its text. Nesting, imports,
      generics and layout come from the shared walks over parts.
- [ ] Phases after lowering (flow, eval, llvm) never name a checked type. New
      code in a phase after the checker does not read source text or a file to
      find a name or a place: if it needs one, its input is missing a fact.
- [ ] One fact, one place: nothing derived is stored, each value has one
      writer, and no flag, guard, `seen` set or parameter threaded through
      calls hides a cause.
- [ ] A user-facing feature works the same in the CLI, the language server and
      the playground. Editor features read the checker's facts; they do not
      work them out again.
- [ ] A restructure has its goal written as a number (places a new type must
      touch, crates that see a type, bodies checked again after an edit),
      measured before and after. Its target design is approved on paper
      before code moves.
- [ ] I checked every claim in the code and cite `file:line`. Another language
      is evidence, not a decision: I run it to see what it does.

## While writing

- [ ] No helper with one caller (unless it splits a function of 60+ lines that
      does several jobs), no wrapper, no alias, no ignored parameter.
- [ ] Names say what the value means when read as plain text: `Enum::Variant`,
      one item per `use`, at most two path levels, no `pub use`, no `*`
      (a test module may `use super::*;`).
- [ ] `pub` only where another crate calls it.
- [ ] No enum or flag whose only job is picking message text.
- [ ] Comments only for the why the code cannot show.
- [ ] User errors go through the shared diagnostics with a code. Panics only
      for broken invariants.
- [ ] No new walk or allocation on a hot path without a measurement.

## Before saying done

- [ ] I reread the whole diff. For each new function, field, parameter and
      `Option`: what already does this, and what cause does it paper over?
- [ ] After changing a representation, I searched code, docs, comments and
      fixtures for the old shape. Callers come from rust-analyzer, not grep
      alone.
- [ ] I tried to break it with programs that mix good and bad cases.
- [ ] Each new test fails when I put the bug back.
- [ ] A language change has `test_programs/` fixtures: positive, marked
      negative, and `target = "i686-linux"` where widths matter. Built with
      `bash scripts/build.sh` and run with `build/bin/peeper`.
- [ ] I ran the focused tests for what changed, and `peeper lsp` over the
      touched fixtures when editor paths changed. The full
      `scripts/check.sh` runs only when the owner asks.
- [ ] I went through this section again after every review fix.
- [ ] My report says what I did not check.

## Git

- [ ] I stop after each step. I commit only when the owner says "commit", and
      only the piece last discussed.
- [ ] I stage paths by name (never `git commit -a`), leave a blank line after
      the subject, and add no trailers or AI attribution.
- [ ] I never remove the README review marker, and I ask before adding it.
- [ ] After `PEEPER_BLESS=1`, I restore every fixture outside the task.
- [ ] No push, merge or other outward action unless told, for that action.

## Talking to the owner

- [ ] Easy words, short sentences, no internal codes or step ids.
- [ ] A direct question gets a direct answer first.
- [ ] When I reverse an earlier recommendation, I say so first and name the
      new fact.
- [ ] Each step: what was wrong, what the code does now, what that fixes.
- [ ] I end with one yes/no question that carries my pick.

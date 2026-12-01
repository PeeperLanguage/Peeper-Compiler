# TODO

What is done and what is left, so a new session can pick the work up.
Last updated 2026-10-31. The entry-point rule moved into `compile::run`,
`lsp/src/server.rs` was split by job, after 2026-10-28's `main` = `70f9e8b6`, and
the playground runs programs through the MIR interpreter (`main` = `1fd7ede7`).

## Toolchain packs and distribution

### How it works now

- Peeper uses only its own LLVM toolchain, in `<installation>/toolchains/native`,
  never a `clang` on the PATH.
- A developer runs `scripts/setup.sh` (or `scripts/setup.ps1` on Windows) once.
  It fills `build/toolchains/native` in one of two ways:
  1. It downloads the pack CI built for this machine, pinned in
     `toolchains/toolchains.lock.json`, and checks its size and sha256.
  2. Otherwise it uses an installed LLVM 23 or newer, or installs the upstream
     release pinned in `toolchains/toolchain-sources.lock.json`.
- `crates/tools/toolchain` is the tool behind it, with three commands:
  - `pack` builds and checks a pack, and writes it with the `tar` and `flate2` crates.
  - `lock` writes the pack records into the lock.
  - `update-sources` looks for new upstream releases.
- A pack id reads `toolchain-<os>-<arch>-<family>-<version>-r<hash>`. A pack holds
  `toolchains/native` and the source's license file. The `SOURCES` table names
  that file per source; llvm-mingw's is `LICENSE.txt`.
- `.github/workflows/build-toolchains.yml` packs on `ubuntu-24.04`,
  `ubuntu-24.04-arm`, `macos-15`, `macos-15-intel`, `windows-2025` and `windows-11-arm`. It
  publishes each pack as a pre-release, and `peeper-bot` opens a PR that updates
  the lock. After CI passes
  and the owner approves, `auto-merge-toolchain.yml` merges it. Agents never
  approve bot PRs.
- `check-toolchain-updates.yml` runs every Monday at 03:23 UTC. It opens a PR
  when LLVM or llvm-mingw has a new release.

### Done

- [x] Linux x86-64 and ARM64 packs.
- [x] macOS ARM64: `ld64.lld` and the SDK lookup, with CI and pack rows. Merged
  in `387f2c01`.
- [x] Windows x86-64, merged in `70f9e8b6`:
  - [x] CI row `windows-2025`, and `cargo test --no-fail-fast` so every test
        crate runs.
  - [x] Tests link folders through a cfg-gated `link_folder`: a symlink on
        Unix, `symlink_dir` on Windows.
  - [x] `project::path_text` spells source paths with `/` on every system,
        and the path tests work everywhere.
  - [x] `.gitattributes`: `* text=auto eol=lf`.
  - [x] The runtime writes program output in binary mode on Windows.
  - [x] The pack is the whole llvm-mingw release (family `llvm-mingw`).
        `setup.ps1` unpacks it with `System32\tar.exe`.
  - [x] The pack step fails when the pack fails.
  - [x] The lock update was merged as PR #171.
- [x] CI, the pack build and CodeQL all pass on `main`.
- [x] Windows ARM64: `windows-11-arm` rows in CI and the pack build, and the pack
  `toolchain-windows-arm64-llvm-mingw-20261020-rb20404288da9` pinned by PR #179.
- [x] macOS Intel: LLVM publishes no macOS x86-64 release, so
  `build-llvm-intel-mac.yml` builds LLVM on `macos-15-intel` (owner's choice,
  2026-11-03; 4 h 31 min of the job's 6 hours) and publishes it here as
  `LLVM-<version>-macOS-X64.tar.xz`, which `toolchain pack` reads as an LLVM
  release. `macos-15-intel` rows in CI and the pack build, pack pinned by PR #181.

### Left

1. [ ] **First release for ARM Linux, ARM Windows and Intel Macs.** `release.yml`,
   the install scripts and `install-check.yml` cover them, but only a `v*` tag and
   publishing it run those.
   - `macos-15-intel` ends in August 2027, and GitHub calls it its last x86-64
     image; `macos-26-intel` has no announced end. After the last one, Intel Macs
     have no CI: decide then whether to keep them.
2. [x] **A release of the Rust compiler.** `release.yml` builds one on a `v*`
   tag, and `v0.3.1` (2026-11-03) is out with `install.sh`, `install.ps1`, one
   archive per machine and `SHA256SUMS`. `install-check.yml` installs it with
   the README's commands after each release.
3. [ ] **Cleanup, owner approval needed, as it cannot be undone:**
   - About 37 old toolchain pre-releases that the lock no longer pins, under the
     old id formats (`llvm23.1.x-r…`, `…-musl1.2.x-r…`, older llvm-mingw dates).
     Keep every release the lock pins.
   - Stale remote branches from the old automation. Each holds 1 to 3 commits
     that never went into `main`; check each before deleting:
     `automation/toolchain-sources-36559425468`,
     `automation/toolchain-sources-36562350067`,
     `automation/toolchains-33495235059`, `feature/toolchain-update-automation`,
     `fix/release-sbom-directory`, `fix/toolchain-source-lock-migration`,
     `fix/windows-arm64-sbom`.

### Notes

- The scheduled update check failed on 2026-10-26: the old jq script wanted a
  `.sig` asset that LLVM 23.1.4 did not have. `eae9ad6f` replaced that script
  with `toolchain update-sources`, and the manual run on 2026-10-28 passed.
  Check the next Monday run.

## Language and compiler

The next steps of the other work in progress:

- **Slices:** step 1 (`&[]T`, `&mut []T`, slicing, loops, spreads) is done.
  Step 2, variadic `...T` parameters, waits on the owner's decision about
  `...mut T`.
- **Features:** enums and `match` (with `Option` as `?T`), strings, and
  methods for all types: built-in types' methods, then families
  `fn<T> T::name where ...`.
- **Constants:** By-value arrays, structs, and ranges, including computed
  values and function arguments/results, use the ordinary MIR evaluator.
  Aggregates cannot yet specialize a generic `const` parameter. Shared references
  and slices into known data (such as `const P = &5;`) need read-only storage
  and symbolic addresses (`docs/ir-design.md`). Each use of an aggregate
  constant writes all of it into a temporary (`lower/src/expression.rs`), so
  `Table[i]` in a loop costs the table's size each pass, so the loop grows
  with the square of the size: 0.17 s for 20,000 elements.
- **Compound assignment:** `+=`, `-=`, `*=`, `/=` and `%=` are done. `<<=`,
  `>>=`, `&=`, `|=` and `^=` are not: the lexer has no tokens for them, so
  each is a syntax error (P0002).
- **Unit and never types** (owner, 2026-11-23): both are needed. Today a
  function with no result gives the built-in `void`
  (`semantic_types/builtin.rs`), and there is no never type for `panic`,
  `return` or a loop that never ends. Open: keep `void`, or replace it.
- **`let` shadowing** (owner, 2026-11-23) needs a decision. Today a second
  `let x` in the same block is T0003, and hiding an outer block's name is
  allowed, silent but for W0018 on an outer `mut` local.
- **Field visibility** (owner, 2026-12-01) is needed. Today a field has
  none: any module that sees a type reads, writes and fills all its fields,
  so `data::Counter::{ count = 1 }` sets a lowercase `count`. A declaration
  is exported by an uppercase first letter (`program::is_exported`). Open:
  how a literal outside the type's module fills a private field. It may set
  it, or only a constructor function can, or fields get default values an
  empty `Type::{}` uses. Today `Counter::{}` is T0029: a literal names every
  field.
- **Expressions as constraints** (decided 2026-11-20, not built):
  `T: Interface` stays the only `:` form, and every other constraint becomes
  a `bool` expression worked out when compiling, such as `N > 0`,
  `is_int(T)` or `Sized(T, 8)`; the `T: is_int` and `T: Sized(8)` forms go.
  Today `where size_of(T) <= 4` is P0002, expected `:`.
- **Formatter:** none yet. `peeper fmt` is an unknown command, and the
  language server does no formatting.
- **Ownership:** drop insertion, for containers, the only owners of heap
  memory: there is no owning pointer type, and `*T` stays raw. Also one function in `check` that answers
  "where can this type appear".
- **Generic types of another module:** `data::Box::<i32>::new()` is T0043,
  "paths with type arguments are not supported", as only a path's first
  segment may take type arguments (`resolve_path` in `check/src/base/scope.rs`).
  In the type's own module, `Box::<i32>::new()` works.
- **Types:** destructuring. Stage 2: each module's MIR lists the types it uses,
  and `Types::extend_from` goes away. Stage 3: stable type keys for incremental
  builds.
- **Architecture:**
  - Check and lower bodies in parallel.
  - Per-kind declaration ids.
- **Dependencies:** `[dependencies]` in `peeper.toml` and `peeper.lock`, waiting
  on the owner's design answers.

## Browser (wasm) build

A web page should highlight code, underline its errors and run it.

What was seen on 2026-10-31:
- The website already highlights Peeper with Shiki and
  `lib/peeper.tmLanguage.json`, so highlighting needs no compiler work.
- A reference for the page: the playground in `Ferret-Language/website`
  (`src/components/Playground.svelte`, `src/lib/compiler.ts`, Monaco). Its
  compiler returns `diagnostics` with line and column, but the page never gives
  them to Monaco, so it shows no underlines, only an output panel. It compiles
  on the Run button, on the main thread.

1. [x] **A wasm program that checks text.** `crates/driver/browser` reads the
   page's files from stdin as JSON and writes one entry per diagnostic to
   stdout: severity, code, full message with help, its place (file, start and
   end line and UTF-16 column), and its related places. It targets `wasm32-wasip1` and assumes
   `x86_64-linux`. About 1 MB, 340 KB gzipped; a small program checks in 25-50 ms.
   - Build: `cargo build -p browser --profile wasm --target wasm32-wasip1`, then
     `node crates/driver/browser/smoke.mjs target/wasm32-wasip1/wasm/browser.wasm`.
     CI runs both on Linux.
   - Wasm's stack is small: 1,000 nested parentheses pass, 2,000 crash the
     instance. A 64 MiB wasm stack made Node segfault, cause unknown. Calls at
     compile time use no host stack, so a constant that recurses forever is
     T0044, as on native.
   - Native `peeper check` overflows its stack on 60,000 nested parentheses.
2. [x] **The page** (in the Website repo). Monaco, as in Ferret's playground,
   with the site's grammar through Shiki. The check runs in a Web Worker a short
   time after typing stops, so typing never waits for it, and each diagnostic
   is an underline with its message on hover. A small WASI shim, and a new
   instance per check so a crash loses nothing.
3. [x] **Run code in the browser.** Done with the MIR interpreter
   (`eval::interpreter::program::run`, through `compile::interpret`), so a page
   needs no clang or LLVM. A request with `"run": true` replies with
   `diagnostics`, the text a terminal prints, and `run`: null when the program
   did not start, or its `output` (ordered pieces, each a `stream` and `text`)
   and `exit_code`. A run has its own worker, which the page stops after 10
   seconds, and it reports limits as panics.
4. [ ] **Input for a running program.** Peeper has no input system yet, so `read`
   is always empty. Design, for when strings land: a run that needs a line stops
   and says so, the page asks, then runs the whole program again with every line
   so far. The wasm stays one-shot.
5. [ ] **A native wasm backend, maybe.** Peeper to wasm from MIR, for programs too
   slow for the interpreter. Not started, and nothing depends on the interpreter
   being the only way to run wasm.
   Before it starts, have lowering write an array literal's counts and check
   (`Check`, as for slices), so a third backend does not copy them: today
   `write_part_counts` and the interpreter's `range_count` each hold the rule.

## Website

The site lives in its own repo at `~/Dev/Peeper/Website` (fumadocs, Next.js).
It is on GitHub as `PeeperLanguage/Website`.

The docs show program outputs as saved text; the `/playground` page highlights,
checks and runs code (see Browser (wasm) build). `public/peeper.wasm` is
built with `npm run checker`, and the commit that updates it names the compiler
commit it came from.

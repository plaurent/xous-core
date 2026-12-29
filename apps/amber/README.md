# Amber

[Amber](https://github.com/BonucciAndrea/amber) is a small, fast array language
of the q/k family (dictionaries, tables, qSQL, temporals), built on ngn/k. This
app runs its interpreter on the Precursor as a REPL. It has a scrollback and
font sizes like the ollama and mail apps, and it runs programs you write in the
edlin app.

```
» t:([]sym:`AAPL`MSFT`AAPL;px:187.3 411.2 187.4;sz:100 250 50)
» select vwap:sz wavg px by sym from t
sym |         vwap
-----------------
AAPL| 187.3333333
MSFT|       411.2
[2 rows x 2 cols]
```

## Using it

Type a line and press Enter. Its result prints below it. Lines typed while one
is still running wait their turn.

**History:** press Enter on an empty line and the last line you entered comes
back into the input line. ↑ and ↓ step to older and newer lines; ← and → move
the cursor to edit one; Enter runs it. ↓ past the newest line empties the input
line and leaves history mode. The last 100 lines are kept, but not between runs
of the app, and lines longer than 127 characters aren't recalled.

| Key | Does |
|-----|------|
| F1 | Programs saved in edlin: run one (`\l name`) or show its source |
| F2 | A short help screen |
| F3 | Switch between scroll mode (↑↓ a line, ←→ a page) and edit mode |
| F4 | Interrupt the running line; font size (Normal, Large, Extra large); clear the screen |

A result too long for the screen opens at its first line in scroll mode. F3
goes back to typing.

**Help:** `\` lists Amber's help topics, and `\X` opens one: `\+` verbs, `\'`
adverbs, `\q` functions, `\j` tables and qSQL, `\k` REPL commands, and more.
The pages are those of Amber's terminal REPL, laid out for the screen.

### Programs from edlin

Write a program in edlin and save it with `w name`. Run it here with F1, or by
typing `\l name`. `\l name.k` also finds a file edlin saved as `name`. The file
is read afresh on every `\l`, so you can edit in edlin and rerun here. Amber
code can read the same files as data: ``read0 `name``.

Amber's own examples are built in too: `\l tour.k`, `\l basics.k` and
`\l practice.k`.

### Differences from Amber on a computer

- **Errors are one line, q-style:** `'type` plus the line with a caret.
  Amber's multi-line diagnostics don't fit the screen.
- **Tables print in ASCII** (`\grid clean`), with no colour. `\grid rounded`,
  `sharp` or `heavy` draws boxes instead, which the app renders as graphics
  because the device fonts have no box-drawing glyphs.
- **Plots still work.** Their braille and box-drawing characters are drawn as
  graphics and sized to the screen.
- **No disk, sockets or threads.** The only files are the standard library and
  edlin's programs. Files Amber writes last until the app closes. `peach` runs
  serially. `hopen` and the splayed-table functions in `hdb.k` don't work.
- **`\v` lists only your own variables.** On a computer it also lists the
  standard library's.
- **`\\` doesn't close the app.** Switch apps to leave.
- **The terminal REPL's commands are the app's.** The app handles `\`, `\X`,
  `\grid`, `\clear` and `\a` itself, because they belong to Amber's terminal
  REPL (`repl.k`), which the app doesn't run. `\p`, `\cd` and the
  terminal's editing keys don't apply. Any other `\word` is a shell command in
  Amber, and there's no shell here, so it gives `'shell`.
- **Limits:**
  - Lines can be up to 8 KB.
  - Each line's output is cut at 64 KB.
  - Recursion goes 1024 deep (tail calls don't count). Deeper gives `'stack`.
  - Amber's heap can grow to 8 MB.
  - Every number is soft-float, because the CPU has no FPU.

## Building

The interpreter is C, compiled by `engine/build.rs` with the `cc` crate. Apple's
clang has no RISC-V target, so install LLVM:

```
brew install llvm
cargo xtask app-image amber        # with other apps: cargo xtask app-image amber edlin ...
```

`build.rs` looks for `/opt/homebrew/opt/llvm/bin/clang` and `llvm-ar`. To use
another clang with the riscv32 target, set `AMBER_CC` and `AMBER_AR`.

On the build machine:

- `cargo test -p amber-engine` tests the interpreter: evaluation, errors,
  programs, interrupting, exits.
- `cargo run -p amber-engine --example repl` gives a plain terminal REPL with
  the app's settings.

Both use the system cc.

## How it's put together

| | |
|---|---|
| `src/main.rs` | Xous server loop and heap limit |
| `src/ui.rs` | Transcript, scrolling, F-key menus, drawing |
| `src/grid.rs` | Text layout on a character grid |
| `src/help.rs` | Amber's help pages (`\`, `\+` ...), from `engine/k/repl-help.txt` |
| `src/history.rs` | Line history, typed back into the IME's input line as edlin retypes a line |
| `src/worker.rs` | The interpreter's thread (2 MB stack) and its output stream |
| `src/programs.rs` | Reads edlin's files from the PDDB |
| `src/predictor.rs` | A no-op IME predictor |
| `engine/` | The `amber-engine` crate: Amber's C, plus a Rust API (`init`, `eval`, `interrupt`, ...) |

### The engine

The engine is Amber's own **wasm32 build**, not its native one. That build is
already freestanding and 32-bit: no threads or sockets, an in-memory file
store, and its own small libc (`csrc/wasmlibc.c`, headers in `csrc/wsys`). It's
compiled for RV32IMAC with `-Dwasm -Dxous`.

What the browser's JavaScript would supply is supplied by Rust in
`engine/src/lib.rs`:

- `js_out`: output
- `js_alloc` / `js_free`: memory
- `js_time`: the clock
- `amb_host_fetch`: files not in the store, such as edlin's programs

`csrc/xous/` adds three things:

- **`xous_shim.h`** is force-included. It renames every libc function Amber
  defines (`open`, `malloc`, `printf`, ...) to `amb_*`, so none can clash with
  Rust's std or the host libc. It also turns C thread-locals into plain
  globals, because on Xous the `tp` register belongs to Rust.
- **`glue.c`** provides the entry points Rust calls. An `exit()` inside Amber
  (`\\`, out of memory) longjmps back to the caller instead of ending the
  process. It also has the REPL's line evaluation, `qsort`, and an `ioctl`
  that reports the screen size for plots.
- **64-bit atomics** for RV32, which has none.

### Changes to Amber's sources

The sources are vendored from upstream Amber 2.9.1 (commit 6ff7f4b). Every
change is marked `xous` and collected in `engine/xous.patch`:

- **Memory:** the Precursor has 16 MB.
  - The allocator's top-level regions are 1 MiB instead of 1 GiB.
  - The symbol store is 256 KB instead of 1 MB.
  - The globals table has 8192 slots instead of 65536.
  - The 16 MB "HFT scratchpad" arena is now 256 KB and made on first use.
  - The `\v` table and the input buffer are smaller.
  - A 900 KB stack frame in group-by-short is replaced with the sort path.
- **Correctness on the device:**
  - `mmap` reports failure, and `munmap` frees.
  - The file store's `open` returns -1 on error. It used to return the
    positive errno, so a missing file looked like fd 2.
  - The environment after `argv` is now terminated. `peach` and `` `env ``
    read past it before.
  - The prime-sieve buffer is aligned. The CPU traps on misaligned loads.
  - Shell commands (`\ls`, `` `x ``) fail with `'shell` straight away. They
    used to hang: the stubbed `pipe()` left its file descriptors unset.
  - Reading or writing a bad file descriptor returns -1. It used to return
    `EBADF` (9), which callers took for 9 bytes read, and looped forever.
- **Features:**
  - Longer file names and more slots in the file store.
  - Files the store lacks are fetched from the host.
  - The interpreter can be interrupted at lambda calls and loop back-jumps.
  - `\v` lists only user variables.
  - Plots read the terminal size.

To move to a newer Amber, copy its `src/` over `engine/csrc/` (keeping
`csrc/xous/`) and the standard-library scripts into `engine/k/`. Then apply
`xous.patch` and fix any rejects. The help pages are the end of `repl.k`, after
its closing `/` line: `awk '/^\/$/{f=1;next} f' repl.k > engine/k/repl-help.txt`.

### What was checked

- On the build machine, the engine passes `tests/engine.rs`, and a sanitizer
  build ran 300+ REPL lines with no misaligned accesses.
- `grid.rs`, `history.rs` and `help.rs` have unit tests. Every help page
  fits the screen at all three font sizes. The history tests check the
  copy of the input line against a model of the IME's editing.
- The app builds and links for `riscv32imac-unknown-xous-elf`. The interpreter
  uses about 1 MB of heap once the standard library is loaded.
- It runs on the Precursor.

## License

The app's Rust code is part of xous-core. The interpreter in `engine/csrc` and
the scripts in `engine/k` are Amber's, under the GNU AGPLv3 (see
`engine/LICENSE` and `engine/NOTICE`). An image that includes this app
therefore contains AGPLv3 code.

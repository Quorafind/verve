# verve-js

`verve-js` is an experimental register-based JavaScript compiler and interpreter
written in Rust. Use it with **small, trusted local scripts**. It builds in its
own Cargo workspace with no Boa, DOM, Node.js, or GUI dependencies. Verve Browser
continues to use Boa.

## Run a script

Run these PowerShell commands from the repository root.

```powershell
$manifest = 'crates/verve-js/Cargo.toml'
cargo run --release --locked --manifest-path $manifest -- -p "function twice(x) { return x * 2 } twice(21)"
cargo run --release --locked --manifest-path $manifest -- --measure crates/verve-js/fixtures/props.js
cargo test --locked --manifest-path $manifest
cargo clippy --locked --manifest-path $manifest --all-targets -- -D warnings
cargo fmt --manifest-path $manifest --check
```

The examples print `42` and `3144192`. Pass `-p` for inline code or supply a
UTF-8 script file. The CLI writes the scalar result to stdout. On error it
writes a diagnostic to stderr and exits with a nonzero status.

`--measure` excludes file I/O and reports three timings in microseconds on
stderr. `compile_us` covers parsing through bytecode generation. `first_us`
measures the first execution. `reuse_median_us` is the median of nine more
runs of the same bytecode, each with fresh state and a result check.

## Compare results

Pass the `verve-js` executable followed by one or more local engines that
support `-p`. This Windows example assumes a debug build of the Verve CLI.

```powershell
python -B crates/verve-js/compare.py crates/verve-js/target/release/verve-js.exe target/debug/verve.exe node
```

Each row shows the case name, the first 12 hex digits of the source SHA-256
after LF normalization, and the shared scalar output. The script checks a
fixed set of inputs. A timeout, failed process, missing result, or mismatch
fails the comparison.

## Embed the interpreter

```rust
use verve_js::{Error, Limits, Program, Value};

fn main() -> Result<(), Error> {
    let script = Program::compile("const row = { id: 21 }; row.id * 2")?;
    let limits = Limits { instructions: 1000, ..Limits::default() };
    assert_eq!(script.run(limits)?, Value::Number(42.0));
    Ok(())
}
```

Oxc 0.146 parses classic scripts, checks early errors, and binds symbols.
The compiler assigns local registers by symbol ID and indexes functions and
static property names. Each `Program::run` creates fresh execution state.

## Supported JavaScript

- Numbers, booleans, `null`, `undefined`, `let`, `const`, block scope,
  conditionals, short-circuit evaluation, `for`, `while`, and direct or
  recursive calls to ordinary top-level functions.
- Arithmetic, remainder, bitwise AND and OR, relational comparisons, and
  strict equality and inequality. Nondecimal integer literals support up to
  128 significant bits. Scripts with a top-level `"use strict"` directive must
  end in an expression statement.
- Object literals with identifier keys and dot access. Missing ordinary keys
  return `undefined`. The interpreter rejects built-in prototype keys, property
  writes, computed keys, and accessors. Objects retain their identity within
  a run and are released together when it ends. Only scalars reach the host.

The subset excludes string values, arrays, closures, exception handling, the
standard library, modules, promises, and the DOM. There is no long-lived
garbage collector or JIT. `Error` distinguishes syntax errors, unsupported
syntax or bindings, unsupported runtime operations, type errors, limit
violations, and interrupts.

## Execution limits

Source files are limited to 16 KiB. The default budget per run is 100 million
instructions, 256 nested calls, and 262,144 object slots. The stack has a hard
limit of 1,048,576 registers. The VM checks the interrupt flag on entry and
every 256 instructions. These budgets exclude recursive parsing and compilation,
so they cannot isolate untrusted page scripts.

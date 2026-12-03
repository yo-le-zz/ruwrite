# Changelog

## v0.5.3

### Added
- **`char` is now its own type, not a disguised `u32`.** `set_static` and
  `local(..).set(..)` previously accepted any 4-byte unsigned value for a
  `char` variable, including one that isn't a valid Unicode scalar value
  (a UTF-16 surrogate half, or anything past `U+10FFFF`) — reading such a
  variable back as `char` is immediate undefined behaviour. `Value::char(c)`
  is now the only way in, so an invalid codepoint is rejected before it's
  ever written; `peek_char`/`poke_char` round out the `peek_*`/`poke_*` pairs.
- **`enum_static` / `set_enum`: rewriting a fieldless (C-like) `static` enum
  by variant name**, instead of by its raw, type-unaware discriminant — Rust's
  `enum Color { Red, Green, Blue }` (any `#[repr]`, or none) and a C/C++
  `enum`/`enum class` are both read the same way. Same reasoning as `char`
  above: `set_static` would accept any discriminant that happens to fit the
  variable's width, including one no variant actually has; `set_enum` only
  ever accepts one of the enum's own, known-by-name variants.

## v0.5.2

### Added
- **`string_static` / `set_string`: rewriting string literals in place.**
  Extends same-size-or-shorter rewriting to the one widely-used type it
  didn't cover yet — a `static`'s own slot never held the string's bytes to
  begin with, only a pointer to them (plus, for a Rust `&str`, a separate
  length):
  - Rust `&str`: a fat pointer (`data_ptr`, `length`). The bytes are patched
    in place (`.rodata`, usually) and `length` is updated in the static's
    own slot — still a same-size integer rewrite, like everything else.
  - C/C++ `char *` / `const char *`: a single pointer to NUL-terminated
    bytes. The new string is simply re-terminated with `\0` at its own
    (shorter or equal) length.
  - Both need the string's current bytes to be found first, which on a
    position-independent (PIE) executable — the default for `rustc` and
    most modern C/C++ toolchains — means resolving a pointer that the file
    stores as `0`, filled in by the loader at run time: ruwrite now reads
    the matching `R_*_RELATIVE` dynamic relocation to get the real address
    instead (x86, x86_64, aarch64, arm and RISC-V). A fixed-address build,
    and formats that store the real address directly (PE, Mach-O), don't
    need this and just work.
  - Statics only for this release; a `&str`/`char *` *local* variable isn't
    supported yet.

## v0.5.1

### Added
- **C++ static data members defined out-of-line** (`int Thing::counter = 42;`,
  outside the class body — the normal way to define one) are now found by
  `exe.variables()` and writable with `set_static()`. The definition DIE
  carries the address but, like an out-of-line method, neither its name nor
  its type — both are only on the declaration inside the class, resolved the
  same way through `DW_AT_specification`.

### Fixed
- **An out-of-line C++ method's return type was always unknown** (`recover()`
  showed no `-> T`, and anything keying off it would have seen `None`): the
  definition DIE doesn't carry `DW_AT_type` either, only the declaration
  does. Same root cause as the static-member fix above, caught by extending
  the out-of-line-method test added in v0.5.0 to actually check the
  recovered signature instead of just the function's name.

## v0.5.0

### Added
- **`FunctionEditor::recover()`**: a best-effort, annotated pseudo-Rust
  reconstruction of a function's body. Explicitly not a decompiler — no
  control-flow reconstruction, no expression inference, no compile
  guarantee — it renders the constructs ruwrite already understands well
  (constant stores to a stack slot, comparisons against one, direct calls,
  returns) as readable lines and leaves everything else as a commented, raw
  disassembly line. Uses DWARF locals/signature when available; falls back
  to stack-offset-derived names otherwise. x86 and x86_64 only.
- **Early support for plain C and C++ binaries**, opened the same way as
  always with `Executable::open_any` (nothing new to call): function
  discovery, disassembly, `recover()`, raw byte patching, and — new in this
  release — local-variable rewriting all work on a C or C++ program compiled
  with debug info (`-g`), not just Rust. C++ out-of-line method definitions
  (declared in a class/namespace, defined elsewhere) are resolved through
  `DW_AT_specification` so they get the same demangled, namespace-qualified
  name `local()`/`function()` expect. Protection (`#[ruwrite::protect]`)
  stays Rust-only — it's a Rust proc-macro.
- **Regression-tested 32-bit x86 and Windows (PE) support.** Both were
  already structurally there (the whole pipeline goes through the `object`
  crate's format-agnostic API), but neither had a test actually exercising
  it; both now do, against a hand-built synthetic ELF32 and PE32+ image,
  the same way the other architectures in `tests/multiarch.rs` are tested.

### Fixed
- **Local variables on a `DW_OP_call_frame_cfa`-based frame base resolved to
  the wrong stack slot** (the common case for GCC/Clang's default `push
  rbp; mov rbp, rsp` prologue; rustc usually emits a plain register instead,
  which is why this went unnoticed). The CFA-to-`rbp`/`ebp` arithmetic had
  its sign backwards, and the `DW_OP_call_frame_cfa; DW_OP_consts <n>;
  DW_OP_plus` form compilers emit for larger frames was read as a bare CFA,
  silently dropping the constant. This is also what made C/C++ local
  rewriting (above) possible at all.

## v0.4.0

### Added
- **Protection is now built into `ruwrite` itself**, through the new internal
  `ruwrite-macros` crate: `#[ruwrite::protect(editable | immutable | protected
  | hide)]` on a function or `static`, and `ruwrite::protect_all!()` for the
  whole executable. The separate `ruwrite-guard` crate is gone.
  - `protected` additionally marks the item for `Executable::integrity_snapshot()`
    / `Executable::verify_integrity()`, a hash-based tamper check the program
    can run against itself.
  - `hide` keeps the item's plain name out of the binary (a hash is stored
    instead) and out of `Executable::functions()` / `variables()`; it is
    honestly documented as not a defence against disassembly.
- **Works without debug info**: `Executable::find_value(value)` recognises a
  variable by its current content in a release build (scanning `.data`,
  `.rodata`, `.data.rel.ro` only, to avoid corrupting unrelated bytes), and
  the new `peek_bool`/`poke_bool` .. `peek_f64`/`poke_f64` pairs read or queue
  a write at a known address without needing a name at all.
- **`Value` named constructors** (`Value::u8(2)`, `Value::i32(-5)`, ...)
  replace Rust literal suffixes (`2u8`) for readability; `Value::size()` and
  `Value::own_type()` describe a value's own width and category.
- **Cascade mode**: `exe.local("f", "x")?.cascade().set(..)` additionally
  flips `<`/`<=`/`>`/`>=` comparisons made directly against the variable's
  stack slot when the new value's signedness differs from the declared type,
  so the rest of the function keeps reading it correctly.
- **Friendlier error for fully inlined functions**: looking up a function the
  compiler folded into every caller (never marked `#[inline(never)]`) now
  reports `Error::Inlined` naming the problem, instead of a plain "not found".

### Fixed
- **Hot-patch addressing**: the load bias (ASLR offset) is now computed from
  an unambiguous anchor (the `PT_LOAD` segment with the smallest file offset,
  matched by exact equality against `/proc/<pid>/maps`) instead of a
  range-containment check that could match more than one mapping and apply a
  patch 0x1000 bytes off its intended address.
- Windows CI flakiness (`PermissionDenied` on freshly written sample
  executables, caused by antivirus scanning): retried with backoff, and the
  runner's temp directory is excluded from Windows Defender.

## v0.3.0

### Added
- **Protection system.** A program declares sensitive parts with the new
  `ruwrite-guard` crate (`protect_function!`, `protect_static!`,
  `protect_all!`). ruwrite reads the declaration from the executable and
  refuses every edit touching them (`Error::Protected`: "defined as sensitive
  and protected"), whatever the API used: function editors, statics, raw
  patches, `nop`, pattern replacement, `commit`, `commit_to`, `commit_hot`.
  The records and the file structure are protected too, so they cannot be
  removed with a raw patch. A stripped executable that declares protections is
  locked completely, since the names cannot be located.
- `Executable::protections()` and `Executable::is_protected()`.
- Compiler-style checks on functions: `returns` checks the value against the
  declared return type (and converts it), refuses to make a `()` function
  return a value; `disable` refuses functions that return a value;
  `redirect_to` refuses targets with a different signature
  (`Error::Rejected`).
- Example `protection`, demo programs `locked_demo` and a protected `target_demo`.

## v0.2.0

### Added
- Mutability guard: ruwrite reads the declaration line of a local variable
  (`let` / `let mut`) from the program's source and refuses to add a new
  assignment to a variable that is not `mut` (`Error::NotMutable`).
- `LocalEditor::mutability()`, `LocalEditor::make_mut()` (explicit opt-in to
  modify a non-`mut` variable) and `Executable::set_source_root()`.
- `LocalEditor::assign_at(address, value)`: inserts `variable = value;` in
  padding left by `Executable::nop`, with the same encoding size as the compiler's.
- `Mutability` public type.

## v0.1.0

### Added
- `Executable`: open a Rust executable (ELF, PE, Mach-O parsing; x86, x86_64,
  aarch64 and other architectures for byte-level edits).
- Inspection: general info, sections, functions (demangled), statics and
  local variables with their types (DWARF).
- Edits: `set_static`, `set_static_bytes`, `local(..).set(..)`,
  `function(..).returns/disable/redirect_to/replace_code`, `patch_bytes`,
  `nop`, `replace_bytes`, `disassemble` (x86).
- Transactional validation: `commit` (atomic, `.orig` backup), `commit_to`,
  `commit_hot` (running process, Linux), `discard`.
- Safety checks: expected bytes verified before writing, overlapping edits
  refused, values range-checked against the variable type.
- `playground/` crate with target programs and end-to-end tests; examples in
  `examples/`; GitHub Actions for tests and releases.

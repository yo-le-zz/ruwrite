# Changelog

## v1.0.0

The project's first stable release: the public API is considered settled
from here on (further breaking changes will bump the major version). No new
reading/rewriting capability over v0.7.0 — this release is about making
what's there hold up, specifically a real portability bug in `vec_static`/
`vec_static_live` that only showed up in CI, on a different `rustc` version
than the one this was developed and first verified against.

### Fixed
- **`vec_static`/`vec_static_live` falsely refused a perfectly ordinary
  `Vec<T>` on some `rustc` versions** (`Error::TypeMismatch`, "a different
  type", even though the `static` really was a scalar-element `Vec`).
  `Vec`'s own backing allocation (`buf: RawVec<T, A>`) is explicitly *not* a
  stable ABI, and `vec_info` (`dwarf.rs`) used to locate the real heap
  pointer inside it by hard-coding the exact chain of wrapper-type field
  names (`RawVec` → `RawVecInner` → `Unique` → `NonNull` → a raw pointer)
  found by probing one specific compiler version — so it broke, silently
  and safely (returning "not a recognised `Vec`" rather than a wrong
  answer, by design) the moment a different `rustc` nested that chain
  differently. `buf` and `len`, `Vec`'s own two top-level fields, are still
  matched by exact name (they've stayed stable); what's reachable *inside*
  `buf` is now found with a small, generic, depth-first search instead
  (`find_pointer`, new in `dwarf.rs`): look at each direct field in
  declaration order, and if it's a raw pointer, or itself contains one,
  that's the hit — a dead-end field (`cap`, a `PhantomData` marker) is
  simply skipped. This is still bounded by a fixed total-work budget, not
  the kind of open-ended recursion `depth` already guards `struct_fields`
  against elsewhere, so it carries no more risk than the exact-chain
  version it replaces, while actually surviving the next time `rustc`
  reshuffles `RawVec`'s insides.

## v0.7.0

### Added
- **`Executable::open_self` / `Executable::commit_self`: a program rewriting
  its own memory while it's running**, to change its own behaviour — no
  external controller, no `pid` passed in from outside. `open_self` opens
  the calling process's own compiled binary (`/proc/self/exe`); `commit_self`
  applies queued edits to the calling process's own live memory. Backed by
  the same hot-patch machinery as `commit_hot(pid)` for an external process:
  a process reading and writing its own memory through `/proc/self/mem`
  needs no `PTRACE_ATTACH` step at all (the kernel's own access check
  trivially allows a process to act on itself), so `commit_self` is simply
  `commit_hot` aimed at the calling process's own pid. Linux only, like every
  other hot-patch call. The usual hot-patch caveat still applies, now
  pointed at the caller's own stack: never rewrite the code of the function
  that's currently running the patch.
- **`Executable::get_path` / `Executable::set_path`: automated, generic edits
  by path, instead of calling a specific method for each kind of value.**
  `NAME`, `NAME.field`, `NAME[index]`, `NAME[index].field` — a small,
  deliberately bounded path expression (`src/path.rs`) that covers exactly
  what the specific, type-shape-aware APIs already read or write (a scalar
  `static`, one of its fields, one of its array elements, one field of one
  element of an array of structs, or — detected automatically — one field
  of the currently active variant of a data-carrying enum), so a config-
  driven list of `(path, value)` edits, or a generic tool built on top of
  `ruwrite`, can target any of them without the caller first working out
  which specific method applies. This is deliberately **not** a general
  expression language: no nested field access past the first (`a.b.c`), no
  chained indices (`a[0][1]`), no bitfields, no wildcards — going any deeper
  would need a genuinely different, open-ended recursive read, the same
  combinatorial-blowup risk `dwarf.rs`'s `depth` guard exists to prevent, so
  a path that asks for more is refused outright (`Error::Parse`, naming
  exactly how deep it tried to go) rather than silently stopping short of
  what it suggests or guessing.

## v0.6.0

### Added
- **`array_static` / `set_array_element`: reading and rewriting one element
  of a fixed-size array, by index.** `set_static_bytes` already let you
  overwrite a `[T; N]` static, but only as one undifferentiated blob of raw
  bytes you had to lay out and bounds-check yourself. `array_static` decodes
  every element through the array's own element type (same `Value`
  encode/decode machinery as every scalar `static`), and `set_array_element`
  writes a single element in place after checking both that `index` is in
  range and that the value's type matches the array's element type —
  neither of which `set_static_bytes` could tell you about. Works the same
  way in Rust (`[i32; 4]`) and C/C++ (`int[4]`), including a C/C++
  multi-dimensional array (`int grid[3][2]`), flattened row-major
  (`grid[r][c]` is flat index `r * cols + c`) and a Rust nested
  array-of-arrays.
- **`struct_static` / `set_struct_field`: reading and rewriting one field of
  a struct, class or union, by name.** Same idea as the array support above,
  applied to `DW_TAG_member`: `struct_static` returns every scalar field's
  current value (a nested struct/array/enum field is left out, since
  there's no `Value` variant to hold one in — not guessed at, not an
  error), and `set_struct_field` writes one named field after checking it
  exists and that the value's type matches. Works in Rust, C and C++.
- **`array_element_fields` / `set_array_element_field`: reading and
  rewriting one field of one element of a fixed-size array of structs**
  (`static GRID: [Point; 4]`), by index and field name — the gap the two
  above each left on their own (one handles arrays of scalars, the other a
  struct's own scalar fields, neither an array *of* structs). Same
  scalar-only, bitfield-skipping rules as `struct_static`/
  `set_struct_field`, applied to one chosen element instead of a whole
  struct `static`. Works the same way in Rust and C/C++.
- **`struct_bitfield` / `set_struct_bitfield`: reading and rewriting a C/C++
  bitfield member (`unsigned int b : 5;`) without disturbing its siblings.**
  A bitfield shares its storage with neighbouring bits, so
  `struct_static`/`set_struct_field` (and `set_static_bytes`) can't touch it
  safely; these two work in bits instead of bytes, sign-extend a signed
  field on read, and range-check against the field's own bit width
  (signed or unsigned) on write. Needs DWARF5's `DW_AT_data_bit_offset`; an
  older compiler's storage-unit-relative `DW_AT_bit_offset` reports the
  member as not found rather than risk an endianness-dependent guess. No
  Rust equivalent — Rust has no bitfield syntax.
- **`enum_variant_name` / `enum_data_static` / `set_enum_variant_field`:
  reading and rewriting a data-carrying Rust enum** (`enum Msg { Quit, Move
  { x: i32, y: i32 }, Write(i32) }`) — as opposed to the fieldless kind
  `enum_static`/`set_enum` already handled. `enum_variant_name` says which
  variant is currently active; `enum_data_static` gives that variant's
  scalar fields alongside it (a nested struct/array/enum field, or a
  bitfield, is left out, same as `struct_static`); `set_enum_variant_field`
  rewrites one of those fields by name. There's no way to switch which
  variant is active through this API — that would also need every field of
  the new variant given a value and the hidden discriminant rewritten, all
  at once, which is `set_static_bytes`'s job. Rust only; a C/C++ tagged
  union is a hand-written pattern, not a single construct to recognise. A
  niche-optimized enum (`Option<&T>`, `Option<bool>`,
  `Option<NonZeroU32>`...), which reuses an invalid bit pattern of its own
  payload instead of a separate discriminant, is cleanly refused
  (`Error::TypeMismatch`) rather than decoded — this is a different DWARF
  shape (a `DW_TAG_variant` with no plain `DW_AT_discr_value`) that isn't
  recognised yet, and guessing at it risks reporting the wrong variant with
  full confidence rather than erroring honestly.
- **`vec_static` / `vec_static_live`: reading a Rust `Vec<T>`'s own
  elements**, straight out of a running program, as an ordinary
  `Vec<Value>` to use like any other — the first API here that reads data
  that doesn't live in the compiled file at all. A `Vec`'s contents are
  heap-allocated at runtime (there's no stable `const` way to push into one
  at compile time), so `vec_static` — which only ever reads the compiled
  file — is almost always empty wherever it's found; `vec_static_live(pid,
  name)` reads the same `Vec` from the live memory of a running process
  instead, following its real, currently-allocated heap pointer, and is
  where this is actually useful. `Vec<T>`'s internal layout isn't a stable
  ABI, so this is recognised by walking its real field names and nesting
  as read from DWARF (`buf` → `RawVec` → `RawVecInner` → `Unique` →
  `NonNull` → a raw pointer, plus `len`), not by assuming fixed byte
  offsets — and refuses cleanly, rather than guessing, the moment a step
  doesn't match. Scalar elements only, for now (a `Vec<Point>` isn't
  supported yet); Rust only — there's no equivalent dynamic-array type
  built into C/C++ to recognise uniformly.

### Fixed
- Preparing this release surfaced a real hang: building a type's full field
  tree recursively, with no depth limit of its own, could blow up on a
  deeply- and widely-nested standard-library type (`String`, `Vec`, and
  the like) reachable from an ordinary function's local variables — not
  just from a `struct_static`-targeted static. Type resolution now only
  expands a struct's fields one level deep (its own, immediate fields),
  never a field's own nested fields, which is all any of these APIs ever
  needed in the first place.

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

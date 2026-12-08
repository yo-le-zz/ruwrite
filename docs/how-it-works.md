# How ruwrite works

## Pipeline

```
Executable::open ──► parse (object)  ── sections, symbols, arch, endianness
                 └─► DWARF (gimli)   ── statics, locals, types, line table (lazy)

edits (set_static, local().set, function().returns ...)
        │  each edit = Patch { file_offset, old bytes, new bytes }
        ▼
   pending queue ── overlap check, size check
        │
        ├─ commit()      all patches verified, then temp file + atomic rename
        ├─ commit_to(p)  same, to another path
        └─ commit_hot(pid)  /proc/<pid>/mem, each patch checked against live memory
```

Nothing touches the target until a `commit*` call. Every `Patch` records the
bytes it expects to replace, so applying a patch prepared for another build
fails with `BytesMismatch` instead of corrupting a binary.

## Modules

| Module | Role |
|--------|------|
| `exe.rs` | `Executable`: loading, inspection, queue, `commit*`, `find_value`/`peek_*`/`poke_*`, integrity snapshots |
| `edit.rs` | `FunctionEditor` and `LocalEditor` (including cascade mode) |
| `dwarf.rs` | DWARF reader: functions, statics, locals, type sizes, line table, fully-inlined functions |
| `code.rs` | machine-code generation (x86, x86_64, aarch64) |
| `x86.rs` | finds/encodes `mov [mem], imm` stores and `cmp`-driven conditional jumps in x86 code |
| `protect.rs` | reads the protection records (v2 format), name and hash matching |
| `mutability.rs` | `let` / `let mut` detection from the source |
| `patch.rs` | `Patch` and the all-or-nothing `PatchSet` |
| `live.rs` | hot patching through `/proc/<pid>/mem`, ELF load-segment bias |
| `value.rs` | `Value`: scalar construction, encoding/decoding and range checks |
| `arch.rs` | architecture, format, byte order |
| `recover.rs` | best-effort pseudo-Rust reconstruction of a function's body (not a decompiler) |
| `demangle.rs` | Rust demangling, then Itanium C++ as a fallback — shared by `exe.rs` (symbol table) and `dwarf.rs` (`DW_AT_linkage_name`) so a function's name agrees between the two |
| `macros/` (`ruwrite-macros` crate) | implementation of `#[ruwrite::protect(..)]`, re-exported by `ruwrite` |

Nothing above is actually Rust-specific except `macros/` (a proc-macro, which
only Rust has) and the `rustc`-marker check gating `open` (`open_any` skips
it). A C or C++ binary built with debug info goes through the exact same
`exe.rs`/`dwarf.rs`/`x86.rs` code.

## How each edit works

**Statics** (`set_static`). DWARF gives the address and type of the variable;
the address is mapped to a file offset through the section table and the new
value is encoded with the variable's width and signedness.

**Locals** (`local(f, v).set(x)`). A local has no address. In an unoptimised
build, `let a: i32 = 3;` is compiled to `mov dword ptr [rsp+0x10], 3`. ruwrite
computes the stack slot from DWARF (`DW_OP_fbreg` + frame base), scans the
function's code for a store of an immediate into exactly that slot with the
same width, and rewrites the immediate. If several stores match, the line
table and the declaration line pick the right one.

The frame base (`DW_AT_frame_base`) is read as one of: a plain register
(`FrameBase::Register`, DWARF register number — rustc's usual choice, e.g.
`DW_OP_breg7` → `rsp`); the canonical frame address, with an optional
constant addend (`FrameBase::Cfa(addend)`, from `DW_OP_call_frame_cfa`
alone, or followed by `DW_OP_consts <n>; DW_OP_plus` — GCC and Clang's usual
choice, and the one that makes a plain C or C++ build work the same way).
For `Cfa`, `slot_of` assumes the standard `push rbp/ebp; mov rbp/ebp,
rsp/esp` prologue, under which the CFA is `rbp + 16` (64-bit: the saved
`rbp` and the return address, one word each) or `ebp + 8` (32-bit);
anything else is `FrameBase::Unknown`, which disables local-variable
editing for that function rather than guessing.

**Mutability** (`mutability`, `make_mut`, `assign_at`). `DW_AT_decl_file` and
`DW_AT_decl_line` locate the `let` of a variable; `mutability.rs` classifies the
pattern (`let mut a`, `let (mut x, y)`). `assign_at` refuses non-`mut`
variables unless `make_mut` was called, then writes a `mov [slot], imm`
encoded like the compiler's (disp8 when it fits) into existing padding.

**Functions** (`returns`, `disable`, `redirect_to`, `replace_code`). The new
code is written at the start of the function; it must fit in the symbol's
size. `returns` uses the shortest encoding (`mov al, 1; ret` for a `bool`).

**Fully inlined functions.** A `DW_TAG_subprogram` with `DW_AT_inline` set but
no address range is the compiler's record of a function it inlined at every
call site (no standalone copy exists). `dwarf.rs` collects these names
separately (`DebugInfo::inlined_only`); `find_function` reports `Error::Inlined`
for one of them instead of a plain "not found".

**Without debug info** (`find_value`, `peek_*`/`poke_*`). No DWARF, no
address: `find_value` scans the data-like sections only (`.data`, `.rodata`,
`.data.rel.ro` — never `.text` or relocation/unwind metadata, which earlier
versions scanned and which made a coincidental byte match corrupt the
binary) for the exact byte pattern of the given value, and reports every
address it occurs at, cross-referenced against the symbol table and any DWARF
statics that happen to be present. `peek_*`/`poke_*` then read or queue a
write at a chosen address directly; `poke_*` queues like every other edit and
is only written at `commit()`.

**Strings** (`string_static`, `set_string`). A `static`'s own slot never
holds a string's bytes, only a pointer to them (plus, for Rust's `&str`, a
separate `length`): `dwarf.rs` names the type `"&str"` (a `DW_TAG_structure_type`
rustc always calls that, `data_ptr` then `length`, each pointer-sized) or
`"*char"` (any `DW_TAG_pointer_type` to a `char` base type, `const` or not —
`*char` regardless, so C's `char *` and `const char *` are found the same
way). Reading the actual bytes means resolving the pointer field first:
`Executable::resolve_pointer` reads it directly if it's already a valid,
non-zero address in the file (a fixed-address build, or a format — PE,
Mach-O — that stores the real address there to begin with); if it's `0`
instead — a position-independent (PIE) build, the default for `rustc` and
most modern toolchains, storing `0` for the loader to fill in with the slide
applied — it looks up the matching `R_*_RELATIVE`-family dynamic relocation
(`relative_relocations`, parsed once at `open` time from `object`'s
`dynamic_relocations()`, ELF only) and uses its addend as the real address
instead. From there, a C string's length comes from scanning for the next
`\0`; a Rust `&str`'s comes straight from its `length` field. `set_string`
requires the replacement to fit in that same length (same rule as every
other edit) and queues two patches for a Rust `&str` (the bytes, and
`length`) but one for a C string (the bytes, re-`\0`-terminated at the new
length).

**`char` and fieldless enums** (`Value::Char`, `enum_static`, `set_enum`).
Both exist to close the same hole: a plain `set_static`/`local(..).set(..)`
only ever checks that a value's *width* matches the variable's — it has no
idea that not every 4-byte pattern is a valid `char` (a UTF-16 surrogate
half, or anything past `U+10FFFF`, makes a `char` read back as one
undefined behaviour), and no idea that not every in-range integer is a
discriminant any variant of a given enum actually has. `dwarf.rs` gives each
its own `Class`/metadata so neither can go through the generic path by
accident: `DW_ATE_UTF` of width 4 becomes `Class::Char` (narrower
`DW_ATE_UTF`, such as `char16_t`, stays `Class::Unsigned` — a UTF-16 code
unit isn't a Unicode scalar value by itself, so there's nothing to validate
it against); `DW_TAG_enumeration_type` collects its `DW_TAG_enumerator`
children into `ScalarType::variants` (name, `DW_AT_const_value`), read by
rustc for *any* fieldless enum regardless of `#[repr]`, and by GCC/Clang for
a plain C `enum` the same way. `set_enum` looks a name up in `variants` and
writes its value through the ordinary signed-integer encoder (sign-extended
back out on read, since a C enum's discriminant can be negative); a name
`variants` doesn't have is `Error::NotFound`, never a guess.

**Arrays** (`array_static`, `set_array_element`). `array_type` in `dwarf.rs`
already computed the whole array's `size` from its element's `size` times
its `DW_TAG_subrange_type` count; it now keeps the element's own
`ScalarType` too, in `ScalarType::element`, instead of throwing it away.
That's all `array_static`/`set_array_element` need: the element count is
`size / element.size`, reading one element is `Value::decode` on its
`element.size`-byte slice, and writing one is the same `Value::encode`
`set_static` already uses — just aimed at `address + index * element.size`
instead of the whole array's own address. Anything beyond a scalar element
(a struct) has no DWARF-derived `ScalarType` to decode against, so it stays
`set_static_bytes`'s job, raw bytes and all — or, for a struct element,
`array_element_fields`/`set_array_element_field` (below).

A `[[i32; 2]; 3]`-shaped Rust array is one nested `DW_TAG_array_type` per
dimension (one `DW_TAG_subrange_type` each), which plain recursion through
`type_at` already handled. A C/C++ `int grid[3][2]`, read via `readelf
--debug-dump=info`, turned out to be a *different* shape: a single
`DW_TAG_array_type` with one `DW_TAG_subrange_type` *child per dimension*,
sharing one element type — code that read only the first subrange (and
`break`'d) silently under-counted and under-sized it to one row. `array_type`
now walks every subrange and multiplies their counts together, flattening
any number of dimensions into one row-major scalar array (`grid[r][c]` is
flat index `r * cols + c`), the same `array_static`/`set_array_element`
already know how to index into.

**Arrays of structs** (`array_element_fields`,
`set_array_element_field`). Resolving a struct element's own `.fields` runs
into the same `depth` guard described under Structs below: `array_type`
always resolved its element at `depth + 1`, so a struct reached through an
array never qualified for the `depth == 0` struct-field expansion, even
for a directly-queried top-level array `static`. The fix only touches that
one call site: an array's element keeps whatever `depth` the array itself
was handed, instead of advancing it. Unlike a struct field or a pointer's
pointee, an array can't be cyclic (that's what the separate `hops` guard
is for) and nesting more arrays around a type can't reproduce the
combinatorial struct-field blow-up `depth` exists to prevent — only
crossing into a struct's *own* fields can, and `struct_fields` still always
does that at `depth + 1` regardless of this change. So a top-level
`static GRID: [Point; 4]` now gets `Point`'s fields populated, exactly like
a plain top-level `Point` static would, while an array reached by
recursing through something else (a struct field, another container) keeps
whatever `depth >= 1` it already had, so its element's fields stay
unexpanded, same as before. `array_element_fields`/`set_array_element_field`
then index into the array the same way `array_static`/`set_array_element`
do, but decode/encode one named field of the chosen element instead of the
whole element — the same scalar-only, bitfield-skipping rules as
`struct_static`/`set_struct_field`.

**Structs** (`struct_static`, `set_struct_field`). `DW_TAG_structure_type`
(Rust and C structs) and `DW_TAG_class_type` (C++ classes) collect their
`DW_TAG_member` children into `ScalarType::fields` — name, byte offset
(`DW_AT_data_member_location`) and the member's own type, same shape as
`EnumVariant`/`element` above. `struct_static` decodes every field whose
type is itself scalar (`Value::decode` again, at `address + field.offset`);
a field that is itself a struct, array or enum is left out, since `Value`
has no variant to hold it in. `set_struct_field` looks a name up in
`fields` and writes through `Value::encode` the same way, so it inherits
the same type check as every other typed setter: a name `fields` doesn't
have is `Error::NotFound`, a non-scalar field or a wrong-shaped value is
`Error::TypeMismatch`.

This is the one place `type_at` had to stop being naive about how far it
recurses. A struct's fields are walked eagerly (not lazily like the rest of
DWARF — there's no per-field entry point to defer to), and a field that is
itself a struct recurses into *its* fields through the very same code path.
Rust's standard types nest both deep and wide (a `String` alone pulls in
`Vec`, `RawVec`, `Unique`, `NonNull`, allocator state, each a struct with
its own fields), so expanding every field of every field, all the way down,
turned one lookup through a type graph like that into a combinatorial
blow‑up — in practice, a hang. The fix is a second counter alongside the
existing cycle-guard `hops`: `depth`, which only advances on a genuine
*structural* step (into a struct's field, an array's element, a pointer's
pointee) and stays put through a transparent one (`typedef`, `const`,
`volatile`, `restrict` — still the same logical type). `fields` is only
ever populated at `depth == 0`: the static or local's own top-level type,
never a type reached by going through it. That's enough, because nothing
reads a field's own nested fields — `struct_static` only ever needs one
level to tell a scalar field from a non-scalar one.

**Bitfields** (`struct_bitfield`, `set_struct_bitfield`). A `DW_TAG_member`
for `int x : 3;` has no `DW_AT_data_member_location` at all — just
`DW_AT_bit_size` and (DWARF5) `DW_AT_data_bit_offset`, the bit offset from
the start of the whole struct. That offset is purely positional (bit 0 is
the least-significant bit of the struct's first byte, bit 8 the
least-significant bit of its second, and so on), the same on big- and
little-endian targets, so reading or writing it needs no endianness
handling of its own — just bit-by-bit extraction/insertion over whichever
raw bytes the bit range spans (`extract_bits`/`write_bits` in `exe.rs`).
`struct_fields` records this shape in `StructField::bits` instead of a byte
`offset`; a field with `DW_AT_bit_size` but no `DW_AT_data_bit_offset` (the
older, storage-unit-relative `DW_AT_bit_offset` convention, ambiguous
without knowing the target's own bit-numbering) is skipped rather than
guessed at, same as an unresolvable PIE pointer. `struct_static`/
`set_struct_field` both skip a bitfield outright — decoding or encoding it
through its declared type's full width would read or clobber the sibling
bits it shares a byte with — and `set_struct_bitfield` does a genuine
read-modify-write over just the bytes the field's bits touch, so every
sibling bit, including other bitfields packed into the same byte, comes
back out exactly as it went in. Range-checking a value against the field's
bit width reuses the same sign-extension idea as a C enum's discriminant,
just at bit granularity instead of byte granularity.

**Data-carrying enums** (`enum_variant_name`, `enum_data_static`,
`set_enum_variant_field`). `enum Msg { Quit, Move { x: i32, y: i32 },
Write(i32) }` compiles to the same `DW_TAG_structure_type` a plain struct
does, but its lone direct child is a `DW_TAG_variant_part` instead of
`DW_TAG_member`s — that's the signal `data_enum_info` in `dwarf.rs` checks
for before falling back to ordinary struct-field collection. Underneath
it: a `DW_AT_discr`-pointed discriminant member, and one `DW_TAG_variant`
per enum variant (`DW_AT_discr_value`), each holding one further member —
the variant's own name (`Move`, or `__0`/`__1`... for a tuple variant,
same naming rustc gives any tuple struct) — whose own type is a further
`DW_TAG_structure_type` with that variant's payload fields. The one
surprise, found by actually reading `rustc`'s output rather than assuming
a shape: that payload type isn't nested under the variant in the DIE tree
at all — it's a *sibling* of the whole `DW_TAG_variant_part`, declared
later and referenced by offset — so `data_enum_info`'s own walk has to
track whether it's still inside `variant_part`'s subtree and ignore
everything once it isn't, rather than misreading a later sibling's own
members as more variants. The payload's fields themselves are plain
`StructField`s, offsets already relative to the enum's own start (not a
nested `0`), so `enum_data_static` reads them exactly like `struct_static`
reads a plain struct's, and `set_enum_variant_field` writes one exactly
like `set_struct_field` — both only ever touching the variant the
discriminant says is already active, never switching it.

Rust also *niche-optimizes* some data-carrying enums — `Option<&T>`,
`Option<bool>`, `Option<NonZeroU32>` and similar types reuse an
otherwise-invalid bit pattern of their own payload (a null pointer, for
`Option<&T>`) instead of storing a separate discriminant byte. Probing this
with real compiled binaries surfaced the shape `data_enum_info` doesn't
decode: one `DW_TAG_variant` inside the same `DW_TAG_variant_part` carries
no plain `DW_AT_discr_value` at all. Treating it like any other variant and
reading whatever happens to come back produced a confidently *wrong*
answer rather than an honest error — a compiled `Some(&42)` static read
back as `"None"` — which is worse than refusing outright. So
`data_enum_info` now treats any variant missing a plain `DW_AT_discr_value`
as a signal that the whole enum uses a shape it doesn't understand, and
returns `None` for the type's `data_enum` entirely (the same `None`
an ordinary, non-enum struct gets), rather than only dropping that one
variant and risking a stale match against whichever variants it did parse.
`enum_variant_name`/`enum_data_static`/`set_enum_variant_field` then see no
`data_enum` and report a clean `Error::TypeMismatch`, the same as calling
them on a type that was never a data-carrying enum to begin with.

**Reading a `Vec<T>`** (`vec_static`, `vec_static_live`). A `Vec`'s
contents are heap-allocated at runtime — there's no stable `const` way to
push into one at compile time — so none of this is in the compiled file to
begin with; reading one meaningfully populated needs a running process.
`vec_info` in `dwarf.rs` recognises `Vec<T>`'s *current* internal layout by
walking its real field names, rather than assuming fixed byte offsets:
probing a real compiled `static mut DATA: Vec<i32>` with
`readelf --debug-dump=info` showed `Vec { buf: RawVec { inner:
RawVecInner { ptr: Unique<u8> { pointer: NonNull<u8> { pointer: *u8 } },
cap: UsizeNoHighBit }, _marker }, len: usize }` — several single-field
wrapper structs deep before reaching the raw pointer, and the pointer
itself type-erased to `*u8` regardless of `T` (the real element type comes
from `Vec`'s own `DW_TAG_template_type_parameter` named `T` instead,
resolved separately).

`buf` and `len` are `Vec`'s own two top-level fields and have stayed
stable across the rustc versions checked against, so those two are still
found by exact name (via the small `member()` helper). What's *inside*
`buf` is not a stable ABI, though, and has already changed shape at least
twice across rustc releases — an older compiler had `Unique<T>` and a
plain `cap: usize` directly on `RawVec`, with no `RawVecInner` in between;
a newer one has been seen varying the exact nesting again. Hard-coding that
inner chain by name broke the moment it changed again, so `find_pointer`
replaces it with a small, generic, depth-first search: starting from
`buf`'s own type, look at each direct field in turn; if a field's type is
itself a raw pointer, that's the one; if it's another struct/union, search
*inside* it the same way; a field that dead-ends in a scalar or marker type
(`cap`, `_marker: PhantomData<T>`) simply isn't it, and the search moves on
to the next field. This is still bounded, not the kind of open-ended
recursion `depth` already guards `struct_fields` against: a fixed `budget`
(total fields visited across the *whole* search, not per branch) is passed
in and decremented on every field looked at, so the total work stays small
and fixed regardless of how many wrapper layers rustc happens to nest
`buf` through on a given version. `vec_info` is computed once whenever a
struct is resolved at `depth == 0`, the same gating `data_enum_info` uses.

With the layout known, `vec_static` reads the `static`'s own bytes (its
`len` and heap-data pointer, at the offsets `vec_info` found) straight out
of the file — honest, if almost always an empty `Vec`, since those bytes
never change after compilation. `vec_static_live(pid, name)` instead reads
that same header from the live memory of a running process (reusing the
bias-finding half of hot patching below, factored out into
`live::locate_process` so a *read* doesn't need to open `/proc/<pid>/mem`
for writing), then follows the pointer it finds — by then a real, live
heap address, needing no bias of its own, unlike the `static`'s own
address — through a second, plain `/proc/<pid>/mem` read
(`live::read_absolute`) to decode `len` elements of `T`, the same
`Value::decode` every other scalar read uses.

**A generic path expression** (`get_path`, `set_path`, `src/path.rs`).
Everything above has its own method because each needs a different
type-shape-aware read/write — a struct's fields, an array's elements, a
data enum's active variant. `get_path`/`set_path` exist for callers who
don't know, ahead of time, which of those shapes a given `static` is (a
config file listing `(path, value)` edits, say), and dispatch to the right
one at runtime instead of making the caller pick.

`path::parse` recognises exactly four shapes — `NAME`, `NAME.field`,
`NAME[index]`, `NAME[index].field` — and nothing more: no `a.b.c` chains,
no chained indices, no wildcards. This isn't an arbitrary restriction, it's
the actual shape of what the specific APIs it dispatches to can already do
(`struct_static`/`array_static`/`array_element_fields`/`enum_data_static`
and their `set_*` counterparts); going any deeper would mean a genuinely
different, recursive read — the same combinatorial-blowup risk `depth`
exists in `dwarf.rs` to prevent — so rather than silently stopping short of
what a longer path suggests, or guessing, parsing simply refuses it
(`Error::Parse`), naming the path so the caller sees exactly how deep it
tried to go. Identifiers are kept to ASCII letters, digits and `_` on
purpose too: a stray character (`->`, say, from a caller thinking in C) is
caught here with a clear message, rather than silently folded into a name
that then just fails to be found later with a less helpful error.

`Executable::get_path`/`set_path` then dispatch on the parsed segments: zero
segments goes straight to `static_value`/`set_static`; one `Field` segment
checks whether the `static`'s type is a recognised data-carrying enum
(`is_data_enum`, via `ScalarType::data_enum`) and calls either
`enum_data_static`/`set_enum_variant_field` or
`struct_static`/`set_struct_field` accordingly; one `Index` segment goes to
`array_static`/`set_array_element`; an `Index` then a `Field` goes to
`array_element_fields`/`set_array_element_field`. Anything else (more than
two segments) is refused with the same `too_deep` message parsing itself
would give for a longer path, kept in `exe.rs` instead of `path.rs` because
only `exe.rs` knows which shapes it can actually serve.

**Self-modification** (`Executable::open_self`, `commit_self`). A process
reading and writing its own memory through `/proc/self/mem` needs no
`PTRACE_ATTACH` step at all — the kernel's `ptrace_may_access()` check
trivially passes for self-access — which means the hot-patch machinery
already built for an external controller patching some *other* running
process (`commit_hot(pid)`, described below) works completely unmodified
the moment `pid` happens to be the calling process's own
(`std::process::id()`). No new low-level mechanism was needed: `open_self`
is `Executable::load` pointed at `/proc/self/exe` (canonicalised to the
real path on disk, since `Executable::load` needs to reopen the file by
path, not by the already-open file descriptor `/proc/self/exe` merely
links to), and `commit_self` is `commit_hot(std::process::id())`. A program
can therefore inspect its own compiled `static`s, decide to change one, and
have that change visible to its own later code — all inside one running
process, no second process watching or driving it. The usual hot-patch
caveat still applies, now pointed at the caller's own stack: don't rewrite
the code of the function that's actually running the patch; rewrite a
`static` it reads, or a function it hasn't called yet.

**Cascade mode** (`LocalEditor::cascade`). Only engages when the value given
to `set`/`set_all` has a different signedness (`Class::Signed` vs
`Class::Unsigned`) than the variable's declared type. `x86.rs` then scans the
whole function for a `cmp` directly against the same stack slot (same base
register and displacement `set` itself resolves the store from) immediately
followed by a conditional jump whose condition reads that comparison as
signed (`jl`/`jge`/`jle`/`jg`) or unsigned (`jb`/`jae`/`jbe`/`ja`). Every one
that does not already match the new signedness gets a single opcode byte
flipped to its counterpart (`flip_condition_byte`): the short `0x7_` form and
the near `0F 8_` form both keep their length, so this is a same-size,
same-form byte edit like any other, queued and verified the same way.
Comparisons made through a register loaded from the slot (not the slot
itself) are not tracked back to it and are left untouched.

**Hot patch** (`commit_hot`). The ELF's `PT_LOAD` segments are read from the
file (`object` crate); the load bias (ASLR offset) is computed from the one
segment with the smallest file offset, matched by *exact* equality against
`/proc/<pid>/maps`'s own `offset` field — not range containment, which can
ambiguously match more than one mapping when segments are page-aligned and
puts the patch at the wrong address. The current bytes are compared with the
expected ones, then written through `/proc/<pid>/mem`, which ignores page
protections for a process with ptrace rights.

## Adding an architecture

Byte-level edits already work everywhere. To support code generation on a new
architecture, add its encodings to `code.rs` (`ret`, `nop_run`, `return_value`,
`jump`) with tests, and declare it in `Arch::supports_code_generation`.

## Protection

`#[ruwrite::protect(editable | immutable | protected | hide)]` and
`ruwrite::protect_all!()` (in the `ruwrite-macros` proc-macro crate,
re-exported by `ruwrite` so nothing else needs to be added as a dependency)
place a small `RUWPROT2` record — magic, target kind, mode, name encoding,
name length, name or a `fnv1a64` hash of it — in the `.ruwprot` section
(`__ruwprot` on Mach-O). `protect.rs` reads them at open; `exe.rs` resolves
each rule to byte ranges (function symbols, data symbols, or a hash matched
against the last segment of a qualified name for `hide`) and stores them as
guards, now carrying a `ProtectionMode` instead of a single immutable/hidden
flag. `push_patch` is the single entry point of every edit, so the check
there covers all APIs; it is repeated before each commit. With any rule
present, bytes outside every section are refused as well. If rules exist but
the symbol table is empty, one guard covers the whole file. `hide`-mode items
are additionally filtered out of `Executable::functions()`/`variables()`, and
`protected`-mode items are the ones `integrity_snapshot()`/`verify_integrity()`
hash (`fnv1a64_bytes`) for later tamper detection.

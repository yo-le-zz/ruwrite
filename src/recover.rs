//! Best-effort reconstruction of a function's body from its machine code and
//! debug info ([`crate::edit::FunctionEditor::recover`]).
//!
//! This is explicitly **not a decompiler**: it does not rebuild control flow
//! (no `if`/`while`/`loop` nesting), it does not infer expressions, and it
//! does not guarantee the result compiles or matches the original source. It
//! recognises the same narrow patterns the rest of `ruwrite` already
//! understands well — a constant written to a variable's stack slot, a
//! comparison against one, a direct call, a return — and renders those as
//! readable pseudo-Rust. Everything else is left as a commented, raw
//! disassembly line instead of a guess dressed up as code.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use iced_x86::{
    Decoder, DecoderOptions, Formatter, Instruction, IntelFormatter, Mnemonic, OpKind, Register,
};

use crate::dwarf::{DwFunction, DwLocal, FrameBase};
use crate::x86;

/// Reconstructs `name`'s body from `code` (its machine code, loaded at
/// `address`) as annotated pseudo-Rust.
///
/// `dwarf`, when available, is used to recover real variable names, types
/// and the function's signature; without it, slots are named from their
/// stack offset and the signature is marked unknown. `resolve_call` turns a
/// direct call's target address into a function name when one is known
/// (typically backed by [`crate::exe::Executable::functions`]).
pub(crate) fn recover(
    name: &str,
    address: u64,
    code: &[u8],
    bitness: u32,
    dwarf: Option<&DwFunction>,
    resolve_call: impl Fn(u64) -> Option<String>,
) -> String {
    let mut out = String::new();

    write_signature(&mut out, name, dwarf);
    out.push_str(
        "    // Best-effort reconstruction from machine code, not a decompiler:\n\
         \u{20}   // control flow is not rebuilt, only annotated, and expressions are\n\
         \u{20}   // not inferred. Lines ruwrite is not confident about are left as a\n\
         \u{20}   // raw instruction comment instead of guessed Rust. Do not assume\n\
         \u{20}   // this compiles or matches the original source exactly.\n",
    );

    let slot_names = named_slots(dwarf, bitness);
    let mut declared: HashSet<(Register, i64)> = HashSet::new();

    let mut decoder = Decoder::with_ip(bitness, code, address, DecoderOptions::NONE);
    let mut formatter = IntelFormatter::new();
    let mut raw = String::new();

    while decoder.can_decode() {
        let insn = decoder.decode();
        if insn.is_invalid() {
            continue;
        }
        let ip = insn.ip();

        if let Some((base, disp, value)) = imm_store(&insn, bitness) {
            write_store(&mut out, &slot_names, &mut declared, base, disp, value);
            continue;
        }

        if let Some((base, disp, value)) = imm_compare(&insn, bitness) {
            let label = label_for(&slot_names, base, disp);
            let _ = writeln!(out, "    // {ip:#x}: compare {label} against {value}");
            continue;
        }

        if let Some(symbol) = x86::condition_symbol(insn.condition_code()) {
            if let Some(target) = branch_target(&insn) {
                let _ = writeln!(
                    out,
                    "    // {ip:#x}: if (last comparison) {symbol} -> jump to {target:#x}"
                );
                continue;
            }
        }

        if insn.mnemonic() == Mnemonic::Call {
            if let Some(target) = branch_target(&insn) {
                match resolve_call(target) {
                    Some(callee) => {
                        let _ = writeln!(out, "    {callee}(/* arguments not reconstructed */);");
                    }
                    None => {
                        let _ = writeln!(out, "    // {ip:#x}: call {target:#x} (unnamed)");
                    }
                }
                continue;
            }
        }

        if insn.mnemonic() == Mnemonic::Ret {
            let _ = writeln!(out, "    return; // see the architecture's return register");
            continue;
        }

        // Anything else: the real instruction, so nothing is hidden behind a
        // wrong guess.
        raw.clear();
        formatter.format(&insn, &mut raw);
        let _ = writeln!(out, "    // {ip:#x}: {raw}");
    }

    out.push_str("}\n");
    out
}

fn write_signature(out: &mut String, name: &str, dwarf: Option<&DwFunction>) {
    match dwarf {
        Some(f) => {
            let params: Vec<String> = f
                .params
                .iter()
                .enumerate()
                .map(|(i, ty)| format!("arg{i}: {}", ty.name))
                .collect();
            let ret = f
                .ret
                .as_ref()
                .map(|t| format!(" -> {}", t.name))
                .unwrap_or_default();
            let _ = writeln!(out, "fn {name}({}){ret} {{", params.join(", "));
        }
        None => {
            let _ = writeln!(out, "fn {name}(/* signature unknown: no debug info */) {{");
        }
    }
}

/// Maps every local's stack slot to its (name, type), when DWARF is
/// available. DWARF parameter names are not currently recorded, so
/// parameters are not included here: only `let`-bound locals.
fn named_slots(dwarf: Option<&DwFunction>, bitness: u32) -> HashMap<(Register, i64), &DwLocal> {
    let mut map = HashMap::new();
    if let Some(f) = dwarf {
        for local in &f.locals {
            if let Some(slot) = slot_of(local, f.frame_base, bitness) {
                map.insert(slot, local);
            }
        }
    }
    map
}

fn slot_of(local: &DwLocal, base: FrameBase, bitness: u32) -> Option<(Register, i64)> {
    match base {
        FrameBase::Register(number) => {
            Some((x86::frame_register(number, bitness)?, local.frame_offset))
        }
        FrameBase::Cfa(addend) if bitness == 64 => {
            Some((Register::RBP, local.frame_offset + addend + 16))
        }
        FrameBase::Cfa(addend) => Some((Register::EBP, local.frame_offset + addend + 8)),
        FrameBase::Unknown => None,
    }
}

fn label_for(slot_names: &HashMap<(Register, i64), &DwLocal>, base: Register, disp: i64) -> String {
    match slot_names.get(&(base, disp)) {
        Some(local) => local.name.clone(),
        None => synthetic_name(base, disp),
    }
}

fn synthetic_name(base: Register, disp: i64) -> String {
    if disp < 0 {
        format!("var_{base:?}_neg{:#x}", -disp)
    } else {
        format!("var_{base:?}_{disp:#x}")
    }
}

fn write_store(
    out: &mut String,
    slot_names: &HashMap<(Register, i64), &DwLocal>,
    declared: &mut HashSet<(Register, i64)>,
    base: Register,
    disp: i64,
    value: i64,
) {
    let key = (base, disp);
    let first_time = declared.insert(key);
    match slot_names.get(&key) {
        Some(local) => {
            if first_time {
                let _ = writeln!(out, "    let {}: {} = {value};", local.name, local.ty.name);
            } else {
                let _ = writeln!(out, "    {} = {value};", local.name);
            }
        }
        None => {
            let synth = synthetic_name(base, disp);
            if first_time {
                let _ = writeln!(
                    out,
                    "    let mut {synth} /* no debug info for this slot */ = {value};"
                );
            } else {
                let _ = writeln!(out, "    {synth} = {value};");
            }
        }
    }
}

/// `mov [base+disp], imm` with no index register — the same store shape
/// [`crate::x86::scan_imm_stores`] finds, decoded for a single instruction.
fn imm_store(insn: &Instruction, bitness: u32) -> Option<(Register, i64, i64)> {
    if insn.mnemonic() != Mnemonic::Mov
        || insn.op0_kind() != OpKind::Memory
        || !x86::is_immediate(insn.op1_kind())
        || insn.memory_index() != Register::None
    {
        return None;
    }
    Some((
        insn.memory_base(),
        x86::signed_displacement(insn.memory_displacement64(), bitness),
        insn.immediate(1) as i64,
    ))
}

/// `cmp [base+disp], imm` with no index register.
fn imm_compare(insn: &Instruction, bitness: u32) -> Option<(Register, i64, i64)> {
    if insn.mnemonic() != Mnemonic::Cmp
        || insn.op0_kind() != OpKind::Memory
        || !x86::is_immediate(insn.op1_kind())
        || insn.memory_index() != Register::None
    {
        return None;
    }
    Some((
        insn.memory_base(),
        x86::signed_displacement(insn.memory_displacement64(), bitness),
        insn.immediate(1) as i64,
    ))
}

fn branch_target(insn: &Instruction) -> Option<u64> {
    match insn.op0_kind() {
        OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64 => {
            Some(insn.near_branch_target())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::{Class, ScalarType};

    fn i32_ty() -> ScalarType {
        ScalarType {
            name: "i32".into(),
            class: Class::Signed,
            size: 4,
            variants: Vec::new(),
            element: None,
            fields: Vec::new(),
            data_enum: None,
            vec: None,
        }
    }

    fn sample_function() -> DwFunction {
        DwFunction {
            name: "demo::compute".into(),
            frame_base: FrameBase::Register(6), // rbp
            ranges: vec![(0, 0)],
            locals: vec![DwLocal {
                name: "a".into(),
                ty: i32_ty(),
                frame_offset: -4,
                decl_line: None,
                decl_file: None,
            }],
            ret: Some(i32_ty()),
            params: vec![],
        }
    }

    #[test]
    fn names_a_known_slot_as_a_let_then_a_plain_assignment() {
        // mov dword ptr [rbp-4], 3 ; mov dword ptr [rbp-4], 9 ; ret
        let code = [
            0xC7, 0x45, 0xFC, 0x03, 0x00, 0x00, 0x00, // mov [rbp-4], 3
            0xC7, 0x45, 0xFC, 0x09, 0x00, 0x00, 0x00, // mov [rbp-4], 9
            0xC3, // ret
        ];
        let f = sample_function();
        let out = recover("demo::compute", 0, &code, 64, Some(&f), |_| None);
        assert!(out.contains("fn demo::compute() -> i32 {"), "{out}");
        assert!(out.contains("let a: i32 = 3;"), "{out}");
        assert!(out.contains("    a = 9;"), "{out}");
        assert!(out.contains("return;"), "{out}");
    }

    #[test]
    fn synthesises_a_name_for_a_slot_with_no_debug_info() {
        let code = [0xC7, 0x45, 0xF8, 0x05, 0x00, 0x00, 0x00]; // mov [rbp-8], 5
        let out = recover("stripped_fn", 0, &code, 64, None, |_| None);
        assert!(out.contains("fn stripped_fn(/* signature unknown"), "{out}");
        assert!(out.contains("no debug info for this slot"), "{out}");
        assert!(out.contains("= 5;"), "{out}");
    }

    #[test]
    fn resolves_a_direct_call_by_name() {
        // call rel32 to an address 5 bytes after this instruction (offset 0)
        let code = [0xE8, 0x00, 0x00, 0x00, 0x00, 0xC3];
        let out = recover("caller", 0, &code, 64, None, |addr| {
            (addr == 5).then(|| "callee".to_string())
        });
        assert!(
            out.contains("callee(/* arguments not reconstructed */);"),
            "{out}"
        );
    }

    #[test]
    fn an_unresolved_call_and_unrecognised_instructions_are_left_as_comments() {
        let code = [0xE8, 0x00, 0x00, 0x00, 0x00]; // call, no resolver match
        let out = recover("caller", 0, &code, 64, None, |_| None);
        assert!(out.contains("(unnamed)"), "{out}");
    }

    #[test]
    fn a_comparison_against_a_named_slot_is_a_comment_not_a_fake_if() {
        // cmp dword ptr [rbp-4], 5 ; jl +2
        let code = [0x83, 0x7D, 0xFC, 0x05, 0x7C, 0x02];
        let f = sample_function();
        let out = recover("demo::compute", 0, &code, 64, Some(&f), |_| None);
        assert!(out.contains("compare a against 5"), "{out}");
        assert!(out.contains("if (last comparison) < -> jump to"), "{out}");
        assert!(!out.contains("    if "), "no fake `if` block: {out}");
    }
}

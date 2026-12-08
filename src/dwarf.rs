//! Extraction of functions, variables and line numbers from DWARF.
//!
//! Only what ruwrite needs is kept, in plain owned structures, so the parsed
//! result outlives the borrowed DWARF sections.

use std::borrow::Cow;

use gimli::{AttributeValue, EndianSlice, Operation, RunTimeEndian, UnitOffset};
use object::{Object, ObjectSection};

use crate::error::{Error, Result};
use crate::value::{Class, ScalarType};

type Slice<'a> = EndianSlice<'a, RunTimeEndian>;
type Dwarf<'a> = gimli::Dwarf<Slice<'a>>;
type Unit<'a> = gimli::Unit<Slice<'a>>;
type Entry<'a> = gimli::DebuggingInformationEntry<Slice<'a>>;

/// Where the compiler expects the "frame base" of a function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameBase {
    /// A plain register, by DWARF number (7 = `rsp`, 6 = `rbp` on x86_64).
    Register(u16),
    /// The canonical frame address (value of the stack pointer before the
    /// call) plus a constant addend — `0` for a bare `DW_OP_call_frame_cfa`,
    /// the compiler's chosen offset for the common `DW_OP_call_frame_cfa;
    /// DW_OP_consts <n>; DW_OP_plus` form GCC and Clang emit for larger
    /// frames.
    Cfa(i64),
    /// Anything else.
    Unknown,
}

/// A local variable stored in the stack frame.
#[derive(Debug, Clone)]
pub struct DwLocal {
    pub name: String,
    pub ty: ScalarType,
    /// Offset from the frame base (`DW_OP_fbreg`).
    pub frame_offset: i64,
    pub decl_line: Option<u32>,
    /// Source file of the declaration, as recorded by the compiler.
    pub decl_file: Option<String>,
}

/// A function described by DWARF.
#[derive(Debug, Clone)]
pub struct DwFunction {
    /// Fully qualified name (`crate::module::function`).
    pub name: String,
    pub frame_base: FrameBase,
    /// Address ranges of the machine code (usually exactly one).
    pub ranges: Vec<(u64, u64)>,
    pub locals: Vec<DwLocal>,
    /// Return type, `None` for `()`.
    pub ret: Option<ScalarType>,
    /// Types of the parameters, in order.
    pub params: Vec<ScalarType>,
}

/// A variable with a fixed address (`static`, `static mut`).
#[derive(Debug, Clone)]
pub struct DwStatic {
    /// Fully qualified name (`crate::module::NAME`).
    pub name: String,
    pub address: u64,
    pub ty: ScalarType,
}

#[derive(Debug, Clone, Copy)]
struct LineRow {
    address: u64,
    line: u32,
    end_sequence: bool,
}

/// Everything extracted from the DWARF sections.
#[derive(Debug, Default)]
pub struct DebugInfo {
    pub functions: Vec<DwFunction>,
    pub statics: Vec<DwStatic>,
    /// Qualified names of functions the compiler fully inlined: a
    /// `DW_TAG_subprogram` exists (so the source-level name is known) but it
    /// has no address range of its own, only inlined copies at call sites.
    pub inlined_only: Vec<String>,
    lines: Vec<LineRow>,
}

impl DebugInfo {
    /// Source line of the instruction at `address`, if the line table covers it.
    pub fn line_at(&self, address: u64) -> Option<u32> {
        let idx = self.lines.partition_point(|row| row.address <= address);
        let row = self.lines.get(idx.checked_sub(1)?)?;
        (!row.end_sequence && row.line != 0).then_some(row.line)
    }
}

/// Parses the DWARF sections of `file`.
pub fn load(file: &object::File<'_>) -> Result<DebugInfo> {
    let endian = if file.is_little_endian() {
        RunTimeEndian::Little
    } else {
        RunTimeEndian::Big
    };

    let sections =
        gimli::DwarfSections::load(|id| -> std::result::Result<Cow<[u8]>, object::Error> {
            match file.section_by_name(id.name()) {
                Some(section) => section.uncompressed_data(),
                None => Ok(Cow::Borrowed(&[][..])),
            }
        })
        .map_err(|e| Error::NoDebugInfo(e.to_string()))?;
    let dwarf: Dwarf<'_> = sections.borrow(|data| EndianSlice::new(data, endian));

    let mut info = DebugInfo::default();
    let mut headers = dwarf.units();
    while let Some(header) = headers.next().map_err(dwarf_error)? {
        let unit = dwarf.unit(header).map_err(dwarf_error)?;
        read_unit(&dwarf, &unit, &mut info).map_err(dwarf_error)?;
    }

    if info.functions.is_empty() && info.statics.is_empty() {
        return Err(Error::NoDebugInfo(
            "the executable has no DWARF debug information (was it stripped?)".into(),
        ));
    }

    // Les lignes d'une même adresse : la fin de séquence passe avant le début
    // de la suivante, afin que la recherche retombe sur le début.
    info.lines
        .sort_by_key(|row| (row.address, !row.end_sequence));
    info.statics
        .sort_by(|a, b| (a.address, &a.name).cmp(&(b.address, &b.name)));
    info.statics
        .dedup_by(|a, b| a.address == b.address && a.name == b.name);
    Ok(info)
}

fn dwarf_error(e: gimli::Error) -> Error {
    Error::NoDebugInfo(e.to_string())
}

/// Position dans l'arbre des DIE : sert à reconstruire les noms qualifiés.
enum Scope {
    Namespace(String),
    Function(Option<usize>, String),
    Other,
}

struct Frame {
    depth: isize,
    scope: Scope,
}

fn read_unit<'a>(dwarf: &Dwarf<'a>, unit: &Unit<'a>, info: &mut DebugInfo) -> gimli::Result<()> {
    read_lines(unit, info)?;

    let mut stack: Vec<Frame> = Vec::new();
    let mut cursor = unit.entries();
    while let Some(entry) = cursor.next_dfs()? {
        let depth = entry.depth();
        while stack.last().is_some_and(|f| f.depth >= depth) {
            stack.pop();
        }

        let scope = match entry.tag() {
            gimli::DW_TAG_namespace => Scope::Namespace(
                string_attr(dwarf, unit, entry, gimli::DW_AT_name)?.unwrap_or_default(),
            ),
            gimli::DW_TAG_subprogram => read_function(dwarf, unit, entry, &stack, info)?,
            gimli::DW_TAG_variable => {
                read_variable(dwarf, unit, entry, &stack, info)?;
                Scope::Other
            }
            gimli::DW_TAG_formal_parameter => {
                read_parameter(dwarf, unit, entry, &stack, info)?;
                Scope::Other
            }
            _ => Scope::Other,
        };

        // On ne mémorise que les nœuds qui ont des enfants à qualifier.
        if entry.has_children() {
            stack.push(Frame { depth, scope });
        }
    }
    Ok(())
}

fn read_lines<'a>(unit: &Unit<'a>, info: &mut DebugInfo) -> gimli::Result<()> {
    let Some(program) = unit.line_program.clone() else {
        return Ok(());
    };
    let mut rows = program.rows();
    while let Some((_, row)) = rows.next_row()? {
        info.lines.push(LineRow {
            address: row.address(),
            line: row
                .line()
                .map_or(0, |l| u32::try_from(l.get()).unwrap_or(0)),
            end_sequence: row.end_sequence(),
        });
    }
    Ok(())
}

/// Nom qualifié construit depuis les espaces de noms et fonctions englobants.
fn qualified(stack: &[Frame], name: &str) -> String {
    let mut parts: Vec<&str> = stack
        .iter()
        .filter_map(|f| match &f.scope {
            Scope::Namespace(n) | Scope::Function(_, n) if !n.is_empty() => Some(n.as_str()),
            _ => None,
        })
        .collect();
    parts.push(name);
    parts.join("::")
}

fn read_function<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
    stack: &[Frame],
    info: &mut DebugInfo,
) -> gimli::Result<Scope> {
    let mut name = string_attr(dwarf, unit, entry, gimli::DW_AT_name)?.unwrap_or_default();
    let mut linkage = linkage_name(dwarf, unit, entry)?;

    // An out-of-line member definition (C++: a method defined outside its
    // class/namespace body) carries neither `DW_AT_name`, `DW_AT_linkage_name`
    // nor (also seen empirically) its return type's `DW_AT_type` — all three
    // are on the declaration DIE it points back to via `DW_AT_specification`
    // (or `DW_AT_abstract_origin` for an inlined instance). One hop covers
    // every compiler seen so far. `decl` is kept for the return type below.
    let mut decl: Option<Entry<'a>> = None;
    if name.is_empty() && linkage.is_none() {
        let spec = entry
            .attr_value(gimli::DW_AT_specification)
            .or_else(|| entry.attr_value(gimli::DW_AT_abstract_origin));
        if let Some(AttributeValue::UnitRef(offset)) = spec {
            if let Ok(found) = unit.entry(offset) {
                name = string_attr(dwarf, unit, &found, gimli::DW_AT_name)?.unwrap_or_default();
                linkage = linkage_name(dwarf, unit, &found)?;
                decl = Some(found);
            }
        }
    }

    // The linkage name, demangled, already is the fully qualified name (and
    // is the one `Executable::functions()` reports for the same symbol via
    // the symbol table) — prefer it over rebuilding a path from the
    // `DW_TAG_namespace` stack, so the two agree and `local()`/`function()`
    // can find this function under the name the user actually sees.
    let full_name = match &linkage {
        Some(mangled) => crate::demangle::demangle_any(mangled).0,
        None => qualified(stack, &name),
    };

    let mut ranges = Vec::new();
    let mut iter = dwarf.die_ranges(unit, entry)?;
    while let Some(range) = iter.next()? {
        if range.begin < range.end {
            ranges.push((range.begin, range.end));
        }
    }
    // Sans code (déclaration, fonction éliminée, ou entièrement « inlinée ») :
    // rien à patcher, mais `DW_AT_inline` permet de distinguer le cas où le
    // compilateur a quand même gardé le nom pour chaque copie en ligne.
    if ranges.is_empty() {
        if !name.is_empty() && entry.attr_value(gimli::DW_AT_inline).is_some() {
            info.inlined_only.push(full_name);
        }
        return Ok(Scope::Function(None, name));
    }

    let ret = if entry.attr_value(gimli::DW_AT_type).is_some() {
        Some(describe_type(dwarf, unit, entry)?)
    } else {
        // Not found directly, and not yet looked up above (a name/linkage
        // that *was* present directly would have skipped that lookup):
        // one more attempt, purely for the type this time.
        let found = match &decl {
            Some(found) => Some(found),
            None => match entry
                .attr_value(gimli::DW_AT_specification)
                .or_else(|| entry.attr_value(gimli::DW_AT_abstract_origin))
            {
                Some(AttributeValue::UnitRef(offset)) => {
                    decl = unit.entry(offset).ok();
                    decl.as_ref()
                }
                _ => None,
            },
        };
        match found {
            Some(found) if found.attr_value(gimli::DW_AT_type).is_some() => {
                Some(describe_type(dwarf, unit, found)?)
            }
            _ => None,
        }
    };
    info.functions.push(DwFunction {
        name: full_name,
        frame_base: frame_base(unit, entry)?,
        ranges,
        locals: Vec::new(),
        ret,
        params: Vec::new(),
    });
    Ok(Scope::Function(Some(info.functions.len() - 1), name))
}

/// `DW_AT_linkage_name`, falling back to the older GNU
/// `DW_AT_MIPS_linkage_name` some compilers still emit.
fn linkage_name<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
) -> gimli::Result<Option<String>> {
    match string_attr(dwarf, unit, entry, gimli::DW_AT_linkage_name)? {
        Some(name) => Ok(Some(name)),
        None => string_attr(dwarf, unit, entry, gimli::DW_AT_MIPS_linkage_name),
    }
}

/// Reads `DW_AT_frame_base`. Recognises three shapes: a bare register (one
/// op), a bare CFA (`DW_OP_call_frame_cfa`, one op), and CFA plus a constant
/// (`DW_OP_call_frame_cfa; DW_OP_consts <n>; DW_OP_plus`, the form GCC and
/// Clang emit once a frame is large enough that the frame base isn't the CFA
/// itself). Anything else is `Unknown` rather than guessed.
fn frame_base(unit: &Unit<'_>, entry: &Entry<'_>) -> gimli::Result<FrameBase> {
    let Some(AttributeValue::Exprloc(expr)) = entry.attr_value(gimli::DW_AT_frame_base) else {
        return Ok(FrameBase::Unknown);
    };
    let mut ops = expr.operations(unit.encoding());
    match ops.next()? {
        Some(Operation::Register { register }) => {
            if ops.next()?.is_none() {
                Ok(FrameBase::Register(register.0))
            } else {
                Ok(FrameBase::Unknown)
            }
        }
        Some(Operation::CallFrameCFA) => {
            let addend = match ops.next()? {
                None => return Ok(FrameBase::Cfa(0)),
                Some(Operation::SignedConstant { value }) => Some(value),
                Some(Operation::UnsignedConstant { value }) => i64::try_from(value).ok(),
                _ => None,
            };
            match (addend, ops.next()?) {
                (Some(addend), Some(Operation::Plus)) if ops.next()?.is_none() => {
                    Ok(FrameBase::Cfa(addend))
                }
                _ => Ok(FrameBase::Unknown),
            }
        }
        _ => Ok(FrameBase::Unknown),
    }
}

fn read_variable<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
    stack: &[Frame],
    info: &mut DebugInfo,
) -> gimli::Result<()> {
    let mut name = string_attr(dwarf, unit, entry, gimli::DW_AT_name)?.unwrap_or_default();
    let mut linkage = linkage_name(dwarf, unit, entry)?;

    // Same split as an out-of-line method (see `read_function`): a C++
    // static data member defined outside its class (`int Thing::counter =
    // 42;`) is a declaration DIE nested in the class, with the name AND the
    // type, and a separate top-level definition DIE with the address,
    // carrying neither — only `DW_AT_specification` pointing back to the
    // declaration. `decl` is kept so the type can be read from it too.
    let mut decl: Option<Entry<'a>> = None;
    if name.is_empty() && linkage.is_none() {
        if let Some(AttributeValue::UnitRef(offset)) = entry.attr_value(gimli::DW_AT_specification)
        {
            if let Ok(found) = unit.entry(offset) {
                name = string_attr(dwarf, unit, &found, gimli::DW_AT_name)?.unwrap_or_default();
                linkage = linkage_name(dwarf, unit, &found)?;
                decl = Some(found);
            }
        }
    }
    if name.is_empty() && linkage.is_none() {
        return Ok(());
    }
    let full_name = match &linkage {
        Some(mangled) => crate::demangle::demangle_any(mangled).0,
        None => qualified(stack, &name),
    };

    let Some(AttributeValue::Exprloc(expr)) = entry.attr_value(gimli::DW_AT_location) else {
        return Ok(());
    };
    let mut ops = expr.operations(unit.encoding());
    let first = ops.next()?;
    if ops.next()?.is_some() {
        return Ok(()); // expression composite (registres, pièces...) : ignorée
    }

    match first {
        Some(Operation::Address { address }) => {
            let ty = match &decl {
                Some(decl) if entry.attr_value(gimli::DW_AT_type).is_none() => {
                    describe_type(dwarf, unit, decl)?
                }
                _ => describe_type(dwarf, unit, entry)?,
            };
            info.statics.push(DwStatic {
                name: full_name,
                address,
                ty,
            });
        }
        Some(Operation::FrameOffset { offset }) => {
            // Variable locale : rattachée à la fonction englobante la plus proche.
            let owner = stack.iter().rev().find_map(|f| match f.scope {
                Scope::Function(idx, _) => Some(idx),
                _ => None,
            });
            if let Some(Some(idx)) = owner {
                let ty = describe_type(dwarf, unit, entry)?;
                let decl_line = entry
                    .attr_value(gimli::DW_AT_decl_line)
                    .and_then(|v| v.udata_value())
                    .and_then(|v| u32::try_from(v).ok());
                let decl_file = declaration_file(dwarf, unit, entry)?;
                info.functions[idx].locals.push(DwLocal {
                    name,
                    ty,
                    frame_offset: offset,
                    decl_line,
                    decl_file,
                });
            }
        }
        _ => {}
    }
    Ok(())
}

fn string_attr<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
    name: gimli::DwAt,
) -> gimli::Result<Option<String>> {
    match entry.attr_value(name) {
        Some(value) => Ok(Some(
            dwarf
                .attr_string(unit, value)?
                .to_string_lossy()
                .into_owned(),
        )),
        None => Ok(None),
    }
}

/// Type d'une variable, réduit à ce qui sert à lire/écrire sa valeur.
fn describe_type<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
) -> gimli::Result<ScalarType> {
    match entry.attr_value(gimli::DW_AT_type) {
        Some(AttributeValue::UnitRef(offset)) => type_at(dwarf, unit, offset, 0, 0),
        _ => Ok(unknown_type()),
    }
}

fn unknown_type() -> ScalarType {
    ScalarType {
        name: "?".into(),
        class: Class::Other,
        size: 0,
        variants: Vec::new(),
        element: None,
        fields: Vec::new(),
        data_enum: None,
        vec: None,
    }
}

fn type_at<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    offset: UnitOffset<usize>,
    hops: u8,
    depth: u8,
) -> gimli::Result<ScalarType> {
    // Garde-fou contre les chaînes de typedef cycliques.
    if hops > 16 {
        return Ok(unknown_type());
    }
    let entry = unit.entry(offset)?;
    let name = string_attr(dwarf, unit, &entry, gimli::DW_AT_name)?;
    let byte_size = entry
        .attr_value(gimli::DW_AT_byte_size)
        .and_then(|v| v.udata_value())
        .unwrap_or(0) as usize;

    match entry.tag() {
        // Transparent wrappers: the same logical type one level down, so
        // `depth` (which controls struct-field expansion below) doesn't
        // advance for these — only `hops` does, as the general cycle guard.
        gimli::DW_TAG_typedef
        | gimli::DW_TAG_const_type
        | gimli::DW_TAG_volatile_type
        | gimli::DW_TAG_restrict_type => match entry.attr_value(gimli::DW_AT_type) {
            Some(AttributeValue::UnitRef(next)) => type_at(dwarf, unit, next, hops + 1, depth),
            _ => Ok(unknown_type()),
        },
        gimli::DW_TAG_base_type => {
            let class = match entry.attr_value(gimli::DW_AT_encoding) {
                Some(AttributeValue::Encoding(enc)) => match enc {
                    gimli::DW_ATE_boolean => Class::Bool,
                    gimli::DW_ATE_signed | gimli::DW_ATE_signed_char => Class::Signed,
                    gimli::DW_ATE_unsigned | gimli::DW_ATE_unsigned_char => Class::Unsigned,
                    // Rust's `char` (always 4 bytes, DW_ATE_UTF). A narrower
                    // `DW_ATE_UTF` (`char16_t`, UTF-16 code units, ...) isn't
                    // a Unicode scalar value by itself, so it's left as a
                    // plain unsigned integer rather than validated as one.
                    gimli::DW_ATE_UTF if byte_size == 4 => Class::Char,
                    gimli::DW_ATE_UTF => Class::Unsigned,
                    gimli::DW_ATE_float => Class::Float,
                    _ => Class::Other,
                },
                _ => Class::Other,
            };
            Ok(ScalarType {
                name: name.unwrap_or_else(|| "?".into()),
                class,
                size: byte_size,
                variants: Vec::new(),
                element: None,
                fields: Vec::new(),
                data_enum: None,
                vec: None,
            })
        }
        gimli::DW_TAG_array_type => array_type(dwarf, unit, &entry, hops, depth),
        // A fieldless (C-like) enum: Rust's `enum Color { Red, Green }` (with
        // or without an explicit `#[repr]`) and a C/C++ `enum`/`enum class`
        // both come through as this, with one `DW_TAG_enumerator` child per
        // named value. `set_enum`/`enum_static` use `variants` to only ever
        // write a discriminant that's actually one of them.
        gimli::DW_TAG_enumeration_type => {
            let variants = enumerator_variants(dwarf, unit, &entry)?;
            Ok(ScalarType {
                name: name.unwrap_or_else(|| "?".into()),
                class: Class::Other,
                size: byte_size,
                variants,
                element: None,
                fields: Vec::new(),
                data_enum: None,
                vec: None,
            })
        }
        // A struct, class or union: `DW_TAG_structure_type`/`DW_TAG_class_type`
        // (C++ classes use the latter; Rust structs and C structs both use
        // the former) collect their `DW_TAG_member` children into `fields`
        // (name, byte offset, own type), read and written by name through
        // `struct_static`/`set_struct_field`. Rust's `&str` is a
        // `DW_TAG_structure_type` too (named `"&str"` below), but it's
        // handled separately by address arithmetic in `string_static`, so
        // populating its `fields` here as well is harmless.
        //
        // Only expanded at `depth == 0` — the static/local's own type, not
        // every struct reachable through it. Rust's standard types nest
        // deeply and widely (a `String` alone pulls in `Vec`, `RawVec`,
        // `Unique`, `NonNull`, allocator state...); fully expanding every
        // field of every field, with no memoisation, turns one lookup into
        // a combinatorial blow-up. Field access only ever targets one named,
        // scalar field of the *queried* struct, so a field's own nested
        // fields (if it's itself a struct) are never actually needed.
        gimli::DW_TAG_structure_type | gimli::DW_TAG_class_type | gimli::DW_TAG_union_type => {
            // A Rust enum that carries data in at least one variant compiles
            // to this same `DW_TAG_structure_type`, but its lone direct
            // child is a `DW_TAG_variant_part` instead of `DW_TAG_member`s —
            // checked (and only fully walked) at `depth == 0`, for the same
            // blow-up reason `fields` below only expands there.
            let data_enum = if depth == 0 {
                data_enum_info(dwarf, unit, &entry, hops)?
            } else {
                None
            };
            let fields = if depth == 0 && data_enum.is_none() {
                struct_fields(dwarf, unit, &entry, hops, depth)?
            } else {
                Vec::new()
            };
            // Same `depth == 0` gating, and for the same reason: `vec_info`
            // walks a fixed, known chain of fields (not arbitrary recursion),
            // but there is still no need to look for it anywhere but the
            // top-level type actually being queried.
            let vec = if depth == 0 && data_enum.is_none() {
                vec_info(dwarf, unit, &entry, hops)?
            } else {
                None
            };
            Ok(ScalarType {
                name: name.unwrap_or_else(|| "?".into()),
                class: Class::Other,
                size: byte_size,
                variants: Vec::new(),
                element: None,
                fields,
                data_enum: data_enum.map(Box::new),
                vec: vec.map(Box::new),
            })
        }
        // `char *` / `const char *`: named uniformly as `*char` regardless of
        // any `const`/`volatile` on the pointee, so `set_string`/`string_static`
        // can recognise a C string by name alone, the same way they recognise
        // a Rust `&str` by its structure name. Any other pointee just gives
        // `*T` — not acted on specially, but readable in `variables()`.
        gimli::DW_TAG_pointer_type => {
            let pointee = match entry.attr_value(gimli::DW_AT_type) {
                Some(AttributeValue::UnitRef(next)) => {
                    Some(type_at(dwarf, unit, next, hops + 1, depth + 1)?)
                }
                _ => None,
            };
            let name = match &pointee {
                Some(p) if p.name == "char" => "*char".to_string(),
                Some(p) => format!("*{}", p.name),
                None => "*void".to_string(),
            };
            Ok(ScalarType {
                name,
                class: Class::Other,
                size: byte_size,
                variants: Vec::new(),
                element: None,
                fields: Vec::new(),
                data_enum: None,
                vec: None,
            })
        }
        _ => Ok(ScalarType {
            name: name.unwrap_or_else(|| "?".into()),
            class: Class::Other,
            size: byte_size,
            variants: Vec::new(),
            element: None,
            fields: Vec::new(),
            data_enum: None,
            vec: None,
        }),
    }
}

/// Every `DW_TAG_enumerator` child of a `DW_TAG_enumeration_type` entry:
/// its name and `DW_AT_const_value`, in declaration order.
fn enumerator_variants<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
) -> gimli::Result<Vec<crate::value::EnumVariant>> {
    let mut variants = Vec::new();
    let mut cursor = unit.entries_at_offset(entry.offset())?;
    cursor.next_dfs()?; // l'entrée de l'énumération elle-même
    while let Some(child) = cursor.next_dfs()? {
        if child.depth() <= 0 {
            break;
        }
        if child.tag() != gimli::DW_TAG_enumerator {
            continue;
        }
        let Some(name) = string_attr(dwarf, unit, child, gimli::DW_AT_name)? else {
            continue;
        };
        let value = match child.attr_value(gimli::DW_AT_const_value) {
            Some(AttributeValue::Sdata(v)) => v as i128,
            Some(AttributeValue::Udata(v)) => v as i128,
            Some(other) => other.udata_value().map(|v| v as i128).unwrap_or(0),
            None => continue,
        };
        variants.push(crate::value::EnumVariant { name, value });
    }
    Ok(variants)
}

/// Every `DW_TAG_member` child of a struct/class/union entry: its name,
/// byte offset (`DW_AT_data_member_location`) and own type, in declaration
/// order. A member with no usable offset or type (a static member stored
/// elsewhere, a `DW_TAG_inheritance` base...) is skipped rather than
/// guessed at — except a bitfield, which has no `DW_AT_data_member_location`
/// at all (its position comes from `DW_AT_data_bit_offset` instead; see
/// `StructField::bits`).
fn struct_fields<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
    hops: u8,
    depth: u8,
) -> gimli::Result<Vec<crate::value::StructField>> {
    let mut fields = Vec::new();
    let mut cursor = unit.entries_at_offset(entry.offset())?;
    cursor.next_dfs()?; // l'entrée du struct/union elle-même
    while let Some(child) = cursor.next_dfs()? {
        if child.depth() <= 0 {
            break;
        }
        if child.tag() != gimli::DW_TAG_member {
            continue;
        }
        let Some(name) = string_attr(dwarf, unit, child, gimli::DW_AT_name)? else {
            continue;
        };
        let byte_location = child
            .attr_value(gimli::DW_AT_data_member_location)
            .and_then(|v| v.udata_value());
        // DWARF5's bitfield shape: no `DW_AT_data_member_location` at all,
        // just a width and a bit offset measured from the start of the
        // whole struct. The older, storage-unit-relative `DW_AT_bit_offset`
        // (no `DW_AT_data_bit_offset`) is a different, endianness-dependent
        // convention this doesn't attempt to reconstruct — such a member is
        // skipped, same as one with no location at all.
        let bits = match (
            child
                .attr_value(gimli::DW_AT_bit_size)
                .and_then(|v| v.udata_value()),
            child
                .attr_value(gimli::DW_AT_data_bit_offset)
                .and_then(|v| v.udata_value()),
        ) {
            (Some(bit_size), Some(bit_offset)) => Some(crate::value::BitField {
                bit_offset: bit_offset as u32,
                bit_size: bit_size as u32,
            }),
            _ => None,
        };
        let offset = match (byte_location, bits) {
            (Some(byte_location), _) => byte_location as usize,
            (None, Some(bits)) => (bits.bit_offset / 8) as usize,
            (None, None) => continue,
        };
        let Some(AttributeValue::UnitRef(type_off)) = child.attr_value(gimli::DW_AT_type) else {
            continue;
        };
        let ty = type_at(dwarf, unit, type_off, hops + 1, depth + 1)?;
        fields.push(crate::value::StructField {
            name,
            offset,
            ty: Box::new(ty),
            bits,
        });
    }
    Ok(fields)
}

/// If `entry` (a struct-shaped entry) is actually a Rust enum carrying data
/// in at least one variant, its `DW_TAG_variant_part`/`DW_TAG_variant`
/// children, resolved into `DataEnum`. `None` for a plain struct, class or
/// union — the lone direct child isn't a `DW_TAG_variant_part` at all.
///
/// Shape (confirmed against real `rustc` output, `-g -C opt-level=0`):
/// the enum's own `DW_TAG_structure_type` has one `DW_TAG_variant_part`
/// child (`DW_AT_discr` pointing at the discriminant member); that in turn
/// has the discriminant `DW_TAG_member` (artificial, `DW_AT_data_member_location`
/// usually `0`) and one `DW_TAG_variant` per enum variant (`DW_AT_discr_value`),
/// each holding exactly one further `DW_TAG_member` — the variant's own name
/// (`Move`, or `__0`/`__1`... for a tuple variant, matching `struct_fields`'
/// own naming) — whose type is a further `DW_TAG_structure_type` with that
/// variant's payload fields, already offset relative to the *enum's* own
/// start (not a nested `0`), exactly like any other struct's fields.
fn data_enum_info<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
    hops: u8,
) -> gimli::Result<Option<crate::value::DataEnum>> {
    let mut cursor = unit.entries_at_offset(entry.offset())?;
    cursor.next_dfs()?; // l'entrée du struct elle-même
    let mut discriminant = None;
    let mut variants = Vec::new();
    let mut current_discr_value = None;
    // Every variant's own payload type (`DW_TAG_structure_type`, holding
    // that variant's fields) is declared as a SIBLING of `variant_part` —
    // not a child of it — and resolved separately, through the `DW_AT_type`
    // offset on the variant's own member (below), not by this traversal.
    // So once `variant_part`'s own subtree has closed (back to `depth == 1`
    // a second time), everything else this walk sees — including any
    // `depth >= 2` entries, which are that sibling struct's own members —
    // belongs to one of those sibling definitions, not to `variant_part`,
    // and is skipped rather than misread as another discriminant or variant.
    let mut in_variant_part = false;
    let mut seen_variant_part = false;
    // Rust also uses `variant_part` for *niche-optimized* enums (`Option<&T>`,
    // `Option<bool>`, `Option<NonZeroU32>`, ...): instead of a separate stored
    // discriminant, one variant reuses an otherwise-invalid bit pattern of its
    // own payload, and that variant's `DW_TAG_variant` carries no plain
    // `DW_AT_discr_value` at all (sometimes none, sometimes a `DW_AT_discr_list`
    // of ranges) — a shape this function doesn't decode. Silently matching it
    // against whatever value happens to be read would misreport which variant
    // is active (confirmed: `Option<&T>` can read back as "None" even when it
    // actually holds `Some`), which is worse than an honest refusal. So any
    // variant missing a plain `DW_AT_discr_value` marks the whole type as
    // unrecognized rather than only dropping that one variant.
    let mut niche_optimized = false;
    while let Some(child) = cursor.next_dfs()? {
        let depth = child.depth();
        if depth <= 0 {
            break;
        }
        if depth == 1 {
            if !seen_variant_part {
                if child.tag() != gimli::DW_TAG_variant_part {
                    // Pas un enum à données : un struct ordinaire.
                    return Ok(None);
                }
                seen_variant_part = true;
                in_variant_part = true;
            } else {
                in_variant_part = false;
            }
            continue;
        }
        if !in_variant_part {
            continue;
        }
        if depth == 2 && child.tag() == gimli::DW_TAG_member {
            let offset = child
                .attr_value(gimli::DW_AT_data_member_location)
                .and_then(|v| v.udata_value())
                .unwrap_or(0) as usize;
            if let Some(AttributeValue::UnitRef(type_off)) = child.attr_value(gimli::DW_AT_type) {
                let ty = type_at(dwarf, unit, type_off, hops + 1, 1)?;
                discriminant = Some((Box::new(ty), offset));
            }
            continue;
        }
        if depth == 2 && child.tag() == gimli::DW_TAG_variant {
            current_discr_value = match child.attr_value(gimli::DW_AT_discr_value) {
                Some(AttributeValue::Sdata(v)) => Some(v as i128),
                Some(AttributeValue::Udata(v)) => Some(v as i128),
                Some(other) => other.udata_value().map(|v| v as i128),
                None => {
                    niche_optimized = true;
                    None
                }
            };
            continue;
        }
        if depth == 3 && child.tag() == gimli::DW_TAG_member {
            let Some(name) = string_attr(dwarf, unit, child, gimli::DW_AT_name)? else {
                continue;
            };
            let Some(AttributeValue::UnitRef(type_off)) = child.attr_value(gimli::DW_AT_type)
            else {
                continue;
            };
            let Some(discr_value) = current_discr_value else {
                continue;
            };
            // `depth: 0` here, not `depth + 1`: the payload struct's own
            // fields are exactly what `enum_data_static` needs decoded, the
            // same way a static's own top-level struct type gets its fields
            // expanded. There are only ever a handful of variants, each
            // with a handful of fields, so this can't blow up the way
            // expanding every nested struct everywhere did.
            let payload_ty = type_at(dwarf, unit, type_off, hops + 1, 0)?;
            variants.push(crate::value::DataVariant {
                name,
                discr_value,
                fields: payload_ty.fields,
            });
        }
    }
    if niche_optimized {
        return Ok(None);
    }
    let Some((discriminant, discriminant_offset)) = discriminant else {
        return Ok(None);
    };
    Ok(Some(crate::value::DataEnum {
        discriminant,
        discriminant_offset,
        variants,
    }))
}

/// The byte offset and type of the direct `DW_TAG_member` child of `entry`
/// (a struct, class or union) named `field`, or `None` if it has no such
/// member. Used by `vec_info` to walk a known, fixed chain of single-purpose
/// wrapper structs one named field at a time, instead of the general,
/// depth-limited `struct_fields`.
fn member<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
    field: &str,
) -> gimli::Result<Option<(usize, UnitOffset<usize>)>> {
    let mut cursor = unit.entries_at_offset(entry.offset())?;
    cursor.next_dfs()?; // l'entrée elle-même
    while let Some(child) = cursor.next_dfs()? {
        if child.depth() <= 0 {
            break;
        }
        if child.tag() != gimli::DW_TAG_member {
            continue;
        }
        if string_attr(dwarf, unit, child, gimli::DW_AT_name)?.as_deref() != Some(field) {
            continue;
        }
        let offset = child
            .attr_value(gimli::DW_AT_data_member_location)
            .and_then(|v| v.udata_value())
            .unwrap_or(0) as usize;
        let Some(AttributeValue::UnitRef(type_off)) = child.attr_value(gimli::DW_AT_type) else {
            continue;
        };
        return Ok(Some((offset, type_off)));
    }
    Ok(None)
}

/// Finds a raw-pointer-typed field reachable from `entry` (a struct, class
/// or union) by unwrapping single-purpose wrapper fields, depth-first, in
/// declaration order — the first field whose own type is a pointer, or
/// that itself contains one at some nested depth, wins. `budget` bounds the
/// *total* number of fields visited across the whole search (not a
/// per-branch limit), so this can never turn into the kind of open-ended
/// recursion `depth` already guards `struct_fields` against elsewhere: it's
/// a small, fixed ceiling on total work, however many fields or however
/// deeply any one of them nests.
///
/// Used by `vec_info` to locate `Vec`'s heap pointer without depending on
/// the *exact* chain of wrapper types and field names (`RawVec` →
/// `RawVecInner` → `Unique` → `NonNull` → a raw pointer, at the time this
/// was first written) that chain takes — which is **not a stable ABI** and
/// has already changed across rustc versions once (an older compiler had
/// `Unique<T>` and a plain `cap: usize` directly on `RawVec`, no
/// `RawVecInner` in between). A field that dead-ends in a scalar, enum or
/// other non-pointer, non-aggregate leaf (`cap`, a `PhantomData` marker...)
/// is simply not it, and the search moves on to the next field instead of
/// misreading it as the pointer.
fn find_pointer<'a>(
    unit: &Unit<'a>,
    entry: &Entry<'a>,
    budget: u8,
) -> gimli::Result<Option<(usize, UnitOffset<usize>)>> {
    if budget == 0 {
        return Ok(None);
    }
    let mut remaining = budget - 1;
    let mut cursor = unit.entries_at_offset(entry.offset())?;
    cursor.next_dfs()?; // l'entrée elle-même
    while let Some(child) = cursor.next_dfs()? {
        if child.depth() <= 0 {
            break;
        }
        // Seulement les membres directs : la récursion dans le type de
        // chacun se fait explicitement ci-dessous, ce curseur ne doit pas
        // descendre tout seul plus bas.
        if child.depth() != 1 || child.tag() != gimli::DW_TAG_member {
            continue;
        }
        let Some(AttributeValue::UnitRef(type_off)) = child.attr_value(gimli::DW_AT_type) else {
            continue;
        };
        if remaining == 0 {
            continue;
        }
        remaining -= 1;
        let offset = child
            .attr_value(gimli::DW_AT_data_member_location)
            .and_then(|v| v.udata_value())
            .unwrap_or(0) as usize;
        let field_entry = unit.entry(type_off)?;
        if field_entry.tag() == gimli::DW_TAG_pointer_type {
            return Ok(Some((offset, type_off)));
        }
        if matches!(
            field_entry.tag(),
            gimli::DW_TAG_structure_type | gimli::DW_TAG_union_type | gimli::DW_TAG_class_type
        ) {
            if let Some((inner_offset, inner_type_off)) =
                find_pointer(unit, &field_entry, remaining)?
            {
                return Ok(Some((offset + inner_offset, inner_type_off)));
            }
        }
    }
    Ok(None)
}

/// Recognises `alloc::vec::Vec<T>`'s current internal layout well enough to
/// locate its length and its heap-data pointer, and the element type `T`.
///
/// `Vec`'s own two top-level fields — `buf` (its backing allocation) and
/// `len` — have been stable across the rustc versions checked against; what
/// has changed before, and might again, is `buf`'s own internal shape, so
/// that part is found generically instead of by a fixed chain of names (see
/// `find_pointer`). The element type itself comes from `Vec`'s own
/// `DW_TAG_template_type_parameter` named `T` — not from the type-erased
/// pointer `find_pointer` locates, which has already lost it. Any step that
/// doesn't match gives up cleanly (`Ok(None)`, the same as for a type that
/// was never a `Vec` at all) rather than misreading some other struct's
/// unrelated fields as `Vec`'s own.
fn vec_info<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
    hops: u8,
) -> gimli::Result<Option<crate::value::VecLayout>> {
    let Some((len_offset, len_type_off)) = member(dwarf, unit, entry, "len")? else {
        return Ok(None);
    };
    let len_ty = type_at(dwarf, unit, len_type_off, hops + 1, 1)?;
    if len_ty.class != Class::Unsigned {
        return Ok(None);
    }

    let Some((buf_offset, buf_type_off)) = member(dwarf, unit, entry, "buf")? else {
        return Ok(None);
    };
    let buf_entry = unit.entry(buf_type_off)?;
    let Some((ptr_offset, raw_ptr_type_off)) = find_pointer(unit, &buf_entry, 8)? else {
        return Ok(None);
    };
    let raw_ptr_entry = unit.entry(raw_ptr_type_off)?;
    if raw_ptr_entry.tag() != gimli::DW_TAG_pointer_type {
        return Ok(None);
    }
    // `usize` and a pointer are always the same width on a given target (4
    // bytes on 32-bit, 8 on 64-bit) — read it from the pointer itself rather
    // than assuming 64-bit, so this works the same on either.
    let width = raw_ptr_entry
        .attr_value(gimli::DW_AT_byte_size)
        .and_then(|v| v.udata_value())
        .unwrap_or(8) as usize;
    if len_ty.size != width {
        return Ok(None);
    }

    let mut element_type_off = None;
    let mut cursor = unit.entries_at_offset(entry.offset())?;
    cursor.next_dfs()?;
    while let Some(child) = cursor.next_dfs()? {
        if child.depth() <= 0 {
            break;
        }
        if child.tag() != gimli::DW_TAG_template_type_parameter {
            continue;
        }
        if string_attr(dwarf, unit, child, gimli::DW_AT_name)?.as_deref() != Some("T") {
            continue;
        }
        if let Some(AttributeValue::UnitRef(off)) = child.attr_value(gimli::DW_AT_type) {
            element_type_off = Some(off);
        }
        break;
    }
    let Some(element_type_off) = element_type_off else {
        return Ok(None);
    };
    // `depth: 0`, same reasoning as `data_enum_info`'s payload resolution:
    // this is the one scalar type `vec_static`/`vec_static_live` need to
    // decode each element with, not a jumping-off point for more recursion.
    let element = type_at(dwarf, unit, element_type_off, hops + 1, 0)?;
    if element.class == Class::Other {
        // Only a scalar element is supported for now — same scope
        // `array_static` started with.
        return Ok(None);
    }

    Ok(Some(crate::value::VecLayout {
        len_offset,
        ptr_offset: buf_offset + ptr_offset,
        width,
        element: Box::new(element),
    }))
}

/// `[T; N]` : taille = taille de T × N. Rust nests arrays of arrays (one
/// `DW_TAG_subrange_type` per `DW_TAG_array_type`), handled by plain
/// recursion through `type_at`; a C/C++ `T m[3][2]` is one `DW_TAG_array_type`
/// with several `DW_TAG_subrange_type` children instead, flattened here into
/// one long row-major array of `T` (see the comment below).
fn array_type<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
    hops: u8,
    depth: u8,
) -> gimli::Result<ScalarType> {
    // Unlike a struct field or a pointer's pointee, an array's element does
    // NOT advance `depth`: an array can't be cyclic the way a pointer can
    // (that's what `hops` guards against separately) and nesting more arrays
    // around a type can't by itself cause the combinatorial struct-field
    // blow-up `depth` exists to prevent — only crossing INTO a struct's own
    // fields can, and `struct_fields` still always does that at `depth + 1`,
    // regardless of this. So a top-level (`depth == 0`) array of structs —
    // `static GRID: [Point; 4]` — gets its element's fields populated, same
    // as a plain top-level struct static would; an array reached by
    // recursing through something else (a struct field, another container)
    // keeps whatever `depth >= 1` it was handed, so its element's fields
    // stay unexpanded, same as today.
    let element = match entry.attr_value(gimli::DW_AT_type) {
        Some(AttributeValue::UnitRef(off)) => type_at(dwarf, unit, off, hops + 1, depth)?,
        _ => return Ok(unknown_type()),
    };

    // Rust always nests ([[i32; 2]; 3] is an array-of-arrays, one
    // `DW_TAG_subrange_type` per `DW_TAG_array_type`), but C/C++'s
    // `int m[3][2]` is a *single* `DW_TAG_array_type` with one
    // `DW_TAG_subrange_type` child per dimension, sharing one element type —
    // so every dimension's count is multiplied together here, flattening a
    // multi-dimensional C array into one long row-major scalar array (index
    // `[r][c]` is flat index `r * 2 + c`), rather than only reading the
    // first dimension and silently under-counting (and under-sizing) the
    // rest.
    let mut count: usize = 1;
    let mut any_subrange = false;
    let mut cursor = unit.entries_at_offset(entry.offset())?;
    cursor.next_dfs()?; // l'entrée du tableau elle-même
    while let Some(child) = cursor.next_dfs()? {
        if child.depth() <= 0 {
            break;
        }
        if child.tag() == gimli::DW_TAG_subrange_type {
            let dim = child
                .attr_value(gimli::DW_AT_count)
                .and_then(|v| v.udata_value())
                .or_else(|| {
                    child
                        .attr_value(gimli::DW_AT_upper_bound)
                        .and_then(|v| v.udata_value())
                        .map(|upper| upper + 1)
                })
                .unwrap_or(0);
            count *= dim as usize;
            any_subrange = true;
        }
    }
    let count = if any_subrange { count } else { 0 };
    Ok(ScalarType {
        name: format!("[{}; {count}]", element.name),
        class: Class::Other,
        size: element.size * count,
        variants: Vec::new(),
        element: Some(Box::new(element)),
        fields: Vec::new(),
        data_enum: None,
        vec: None,
    })
}

/// Chemin du fichier source où la variable est déclarée (`DW_AT_decl_file`).
fn declaration_file<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
) -> gimli::Result<Option<String>> {
    let Some(AttributeValue::FileIndex(index)) = entry.attr_value(gimli::DW_AT_decl_file) else {
        return Ok(None);
    };
    let Some(program) = unit.line_program.as_ref() else {
        return Ok(None);
    };
    let header = program.header();
    let Some(file) = header.file(index) else {
        return Ok(None);
    };
    let name = dwarf
        .attr_string(unit, file.path_name())?
        .to_string_lossy()
        .into_owned();
    if name.starts_with('/') {
        return Ok(Some(name));
    }
    let mut path = String::new();
    if let Some(dir) = file.directory(header) {
        path.push_str(&dwarf.attr_string(unit, dir)?.to_string_lossy());
    }
    if !path.starts_with('/') {
        if let Some(comp_dir) = &unit.comp_dir {
            let base = comp_dir.to_string_lossy().into_owned();
            path = if path.is_empty() {
                base
            } else {
                format!("{base}/{path}")
            };
        }
    }
    if !path.is_empty() && !path.ends_with('/') {
        path.push('/');
    }
    path.push_str(&name);
    Ok(Some(path))
}

/// Paramètre formel : ajouté au type de signature de la fonction englobante.
fn read_parameter<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
    stack: &[Frame],
    info: &mut DebugInfo,
) -> gimli::Result<()> {
    let owner = stack.iter().rev().find_map(|f| match f.scope {
        Scope::Function(idx, _) => Some(idx),
        _ => None,
    });
    if let Some(Some(idx)) = owner {
        let ty = describe_type(dwarf, unit, entry)?;
        info.functions[idx].params.push(ty);
    }
    Ok(())
}

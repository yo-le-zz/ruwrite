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
        Some(AttributeValue::UnitRef(offset)) => type_at(dwarf, unit, offset, 0),
        _ => Ok(unknown_type()),
    }
}

fn unknown_type() -> ScalarType {
    ScalarType {
        name: "?".into(),
        class: Class::Other,
        size: 0,
        variants: Vec::new(),
    }
}

fn type_at<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    offset: UnitOffset<usize>,
    hops: u8,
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
        gimli::DW_TAG_typedef
        | gimli::DW_TAG_const_type
        | gimli::DW_TAG_volatile_type
        | gimli::DW_TAG_restrict_type => match entry.attr_value(gimli::DW_AT_type) {
            Some(AttributeValue::UnitRef(next)) => type_at(dwarf, unit, next, hops + 1),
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
            })
        }
        gimli::DW_TAG_array_type => array_type(dwarf, unit, &entry, hops),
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
            })
        }
        // `char *` / `const char *`: named uniformly as `*char` regardless of
        // any `const`/`volatile` on the pointee, so `set_string`/`string_static`
        // can recognise a C string by name alone, the same way they recognise
        // a Rust `&str` by its structure name. Any other pointee just gives
        // `*T` — not acted on specially, but readable in `variables()`.
        gimli::DW_TAG_pointer_type => {
            let pointee = match entry.attr_value(gimli::DW_AT_type) {
                Some(AttributeValue::UnitRef(next)) => Some(type_at(dwarf, unit, next, hops + 1)?),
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
            })
        }
        _ => Ok(ScalarType {
            name: name.unwrap_or_else(|| "?".into()),
            class: Class::Other,
            size: byte_size,
            variants: Vec::new(),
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

/// `[T; N]` : taille = taille de T × N (une seule dimension, comme rustc).
fn array_type<'a>(
    dwarf: &Dwarf<'a>,
    unit: &Unit<'a>,
    entry: &Entry<'a>,
    hops: u8,
) -> gimli::Result<ScalarType> {
    let element = match entry.attr_value(gimli::DW_AT_type) {
        Some(AttributeValue::UnitRef(off)) => type_at(dwarf, unit, off, hops + 1)?,
        _ => return Ok(unknown_type()),
    };

    let mut count = None;
    let mut cursor = unit.entries_at_offset(entry.offset())?;
    cursor.next_dfs()?; // l'entrée du tableau elle-même
    while let Some(child) = cursor.next_dfs()? {
        if child.depth() <= 0 {
            break;
        }
        if child.tag() == gimli::DW_TAG_subrange_type {
            count = child
                .attr_value(gimli::DW_AT_count)
                .and_then(|v| v.udata_value())
                .or_else(|| {
                    child
                        .attr_value(gimli::DW_AT_upper_bound)
                        .and_then(|v| v.udata_value())
                        .map(|upper| upper + 1)
                });
            break;
        }
    }

    let count = count.unwrap_or(0) as usize;
    Ok(ScalarType {
        name: format!("[{}; {count}]", element.name),
        class: Class::Other,
        size: element.size * count,
        variants: Vec::new(),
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

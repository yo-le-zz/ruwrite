//! The [`Executable`] type: loading, inspection, edits and `commit`.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use object::{Object, ObjectSection, ObjectSymbol, SymbolKind};

use crate::arch::{Arch, Endian, Info};
use crate::code;
use crate::dwarf::{self, DebugInfo, DwFunction, DwStatic};
use crate::edit::{FunctionEditor, LocalEditor};
use crate::error::{Error, Result};
use crate::live;
use crate::patch::{checked_range, Patch, PatchSet};
use crate::path::{self, Segment};
use crate::protect::{self, Guard, Protection, ProtectionMode, ProtectionTarget, RawTarget, Rule};
use crate::value::{Class, ScalarType, Value};

/// A section of the executable.
#[derive(Debug, Clone)]
pub struct Section {
    /// Section name (`.text`, `.rodata`, ...).
    pub name: String,
    /// Virtual address once loaded.
    pub address: u64,
    /// Size in bytes.
    pub size: u64,
    /// Offset in the file, `None` for sections that only exist in memory (`.bss`).
    pub file_offset: Option<u64>,
    /// `true` for code sections.
    pub executable: bool,
    /// `true` for sections that are writable at run time.
    pub writable: bool,
}

/// A function found in the symbol table.
#[derive(Debug, Clone)]
pub struct Function {
    /// Readable name, without the trailing hash (`demo::compute`).
    pub name: String,
    /// Raw symbol name as stored in the file.
    pub mangled: String,
    /// Virtual address of the first instruction.
    pub address: u64,
    /// Size of the machine code in bytes.
    pub size: u64,
    /// Offset of the first instruction in the file.
    pub file_offset: Option<u64>,
}

/// A variable discovered through the debug information.
#[derive(Debug, Clone)]
pub struct Variable {
    /// Fully qualified name for statics, plain name for locals.
    pub name: String,
    /// Type as written in the source (`i32`, `[u8; 4]`, ...).
    pub ty: String,
    /// Size in bytes.
    pub size: u64,
    /// Where the variable lives.
    pub kind: VariableKind,
}

/// How a string-shaped static is laid out in memory, decided from its
/// DWARF type name. See [`Executable::string_static`] and
/// [`Executable::set_string`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StringLayout {
    /// Rust `&str`: a fat pointer, `data_ptr` then `length` (each
    /// pointer-sized).
    RustSlice,
    /// C/C++ `char *` / `const char *`: a single pointer to NUL-terminated
    /// bytes, with no separate length field.
    CString,
}

/// Storage of a [`Variable`].
#[derive(Debug, Clone)]
pub enum VariableKind {
    /// A `static`: fixed address in the loaded image.
    Static {
        /// Virtual address.
        address: u64,
        /// Offset in the file, `None` when the bytes only exist at run time.
        file_offset: Option<u64>,
    },
    /// A local variable living in the stack frame of a function.
    Local {
        /// Fully qualified name of the owning function.
        function: String,
        /// Line of the declaration, when known.
        decl_line: Option<u32>,
    },
}

/// A place in memory whose current bytes match a value given to
/// [`Executable::find_value`].
#[derive(Debug, Clone, PartialEq)]
pub struct ValueMatch {
    /// Virtual address of the match.
    pub address: u64,
    /// Size in bytes of the matched value.
    pub size: u64,
    /// Symbol name at this address, when one is known (works without DWARF
    /// when the symbol table has it; falls back to DWARF statics otherwise).
    pub name: Option<String>,
}

/// Hashes of every `#[protect(protected)]` part, taken at one point in time.
/// Opaque: build one with [`Executable::integrity_snapshot`] and compare it
/// later with [`Executable::verify_integrity`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntegritySnapshot {
    entries: Vec<(String, u64)>,
}

/// One difference found by [`Executable::verify_integrity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityViolation {
    /// Which protected part this is about.
    pub what: String,
    /// What changed about it.
    pub kind: IntegrityIssue,
}

/// What kind of difference [`IntegrityViolation`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityIssue {
    /// Its bytes no longer match the snapshot.
    Changed,
    /// It was in the snapshot but is not protected any more.
    Missing,
    /// It is protected now but was not in the snapshot.
    New,
}

/// Summary returned by the `commit*` methods.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitReport {
    /// Number of edits applied.
    pub patches: usize,
    /// Number of bytes written.
    pub bytes: usize,
    /// File written, for `commit` and `commit_to`.
    pub path: Option<PathBuf>,
    /// Backup of the previous file, if one was created by this commit.
    pub backup: Option<PathBuf>,
    /// Process that was patched, for `commit_hot`.
    pub pid: Option<u32>,
}

/// A compiled Rust executable opened for inspection and rewriting.
///
/// Edits are queued, then applied all at once by [`commit`](Self::commit) (the
/// file), [`commit_to`](Self::commit_to) (a copy) or
/// [`commit_hot`](Self::commit_hot) (a running process). Until then nothing
/// is modified, and [`discard`](Self::discard) throws the queue away.
pub struct Executable {
    path: PathBuf,
    image: Vec<u8>,
    info: Info,
    sections: Vec<Section>,
    functions: Vec<Function>,
    debug: OnceLock<std::result::Result<DebugInfo, String>>,
    pending: PatchSet,
    backup: bool,
    source_root: Option<PathBuf>,
    forced_mut: HashSet<(String, String)>,
    protections: Vec<Protection>,
    guards: Vec<Guard>,
    data_symbols: Vec<(String, u64, u64)>,
    /// `(place, target)` for every `R_*_RELATIVE`-style dynamic relocation,
    /// sorted by `place`. A position-independent (PIE) build stores a `0` in
    /// a static's pointer field and leaves the real target address only
    /// here, for the loader to fill in; resolving a `&str`'s `data_ptr` or a
    /// C `char *` needs this when the direct bytes don't already resolve.
    relative_relocs: Vec<(u64, u64)>,
}

impl fmt::Debug for Executable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Executable")
            .field("path", &self.path)
            .field("info", &self.info)
            .field("pending", &self.pending.as_slice().len())
            .finish_non_exhaustive()
    }
}

/// Résultat de l'analyse initiale du fichier.
struct Parsed {
    info: Info,
    sections: Vec<Section>,
    functions: Vec<Function>,
    /// Statics repérées par la table de symboles (nom lisible, adresse, taille).
    data_symbols: Vec<(String, u64, u64)>,
    rules: Vec<Rule>,
    rules_section: Option<(u64, u64)>,
    relative_relocs: Vec<(u64, u64)>,
}

/// Generates a `peek_*` / `poke_*` pair for one scalar type: read or write it
/// at a raw address, with no name and no debug information needed.
macro_rules! peek_poke {
    ($peek:ident, $poke:ident, $prim:ty, $value_ctor:path, $variant:ident) => {
        #[doc = concat!("Reads a `", stringify!($prim), "` at this address.")]
        pub fn $peek(&self, address: u64) -> Result<$prim> {
            let probe = $value_ctor(<$prim>::default());
            let ty = probe.own_type();
            let bytes = self.read_bytes(address, ty.size)?;
            match Value::decode(bytes, &ty, self.endian())? {
                Value::$variant(v) => Ok(v),
                _ => unreachable!(),
            }
        }

        #[doc = concat!(
            "Writes a `", stringify!($prim), "` at this address (queued like every other edit)."
        )]
        pub fn $poke(&mut self, address: u64, value: $prim) -> Result<&mut Self> {
            let value = $value_ctor(value);
            let ty = value.own_type();
            let bytes = value.encode(&ty, self.endian())?;
            self.patch_bytes(address, &bytes)
        }
    };
}

impl Executable {
    /// Opens a Rust executable.
    ///
    /// Fails with [`Error::NotRust`] when the file does not look like it was
    /// built by `rustc`; use [`open_any`](Self::open_any) to skip that check.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::load(path.as_ref(), true)
    }

    /// Opens any ELF, PE or Mach-O executable without checking that it is Rust.
    pub fn open_any(path: impl AsRef<Path>) -> Result<Self> {
        Self::load(path.as_ref(), false)
    }

    /// Opens the currently running program's own executable — the file
    /// backing `/proc/self/exe` — so it can inspect and, with
    /// [`commit_self`](Self::commit_self), rewrite its *own* memory while
    /// it keeps running. Linux only (there is no cross-platform
    /// equivalent of `/proc/self/exe` for a running process to read its
    /// own on-disk image back).
    ///
    /// This is ordinary hot patching ([`commit_hot`](Self::commit_hot))
    /// aimed at the calling process's own `pid`, nothing more — a process
    /// can always read and ptrace-write its own memory, no attach step
    /// needed, which is what makes this work at all.
    #[cfg(target_os = "linux")]
    pub fn open_self() -> Result<Self> {
        // Résolu en un vrai chemin plutôt que gardé comme `/proc/self/exe`
        // littéral : plus lisible dans les messages d'erreur et dans
        // `CommitReport`, et évite toute confusion avec le lien magique
        // lui-même.
        let real = fs::canonicalize("/proc/self/exe")
            .map_err(|e| Error::io(Path::new("/proc/self/exe"), e))?;
        Self::load(&real, false)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn open_self() -> Result<Self> {
        Err(Error::unsupported("open_self", std::env::consts::OS))
    }

    fn load(path: &Path, require_rust: bool) -> Result<Self> {
        let image = fs::read(path).map_err(|e| Error::io(path, e))?;
        let parsed = parse(&image)?;
        if require_rust && !parsed.info.is_rust {
            return Err(Error::NotRust(path.to_path_buf()));
        }
        let (protections, guards) = build_guards(&parsed);
        let data_symbols = parsed.data_symbols.clone();
        Ok(Executable {
            path: path.to_path_buf(),
            image,
            info: parsed.info,
            sections: parsed.sections,
            functions: parsed.functions,
            debug: OnceLock::new(),
            pending: PatchSet::default(),
            backup: true,
            source_root: None,
            forced_mut: HashSet::new(),
            protections,
            guards,
            data_symbols,
            relative_relocs: parsed.relative_relocs,
        })
    }

    // ------------------------------------------------------------------
    // Informations
    // ------------------------------------------------------------------

    /// Path of the file this executable is bound to.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Format, architecture, byte order and other general facts.
    pub fn info(&self) -> &Info {
        &self.info
    }

    /// Sections of the executable.
    pub fn sections(&self) -> &[Section] {
        &self.sections
    }

    /// Functions found in the symbol table, sorted by address.
    ///
    /// The list is empty for a stripped executable; [`function`](Self::function)
    /// then cannot be used, but byte-level patching still works.
    pub fn functions(&self) -> Vec<Function> {
        self.functions
            .iter()
            .filter(|f| !f.file_offset.is_some_and(|o| self.is_hidden(o, f.size)))
            .cloned()
            .collect()
    }

    /// Statics and locals described by the DWARF debug information.
    ///
    /// Fails with [`Error::NoDebugInfo`] when the executable has none
    /// (release builds usually do not; set `debug = true` in the profile).
    pub fn variables(&self) -> Result<Vec<Variable>> {
        let debug = self.debug()?;
        let mut vars = Vec::new();
        for st in &debug.statics {
            let file_offset = self.vaddr_to_offset(st.address);
            if file_offset.is_some_and(|o| self.is_hidden(o, st.ty.size as u64)) {
                continue;
            }
            vars.push(Variable {
                name: st.name.clone(),
                ty: st.ty.name.clone(),
                size: st.ty.size as u64,
                kind: VariableKind::Static {
                    address: st.address,
                    file_offset,
                },
            });
        }
        for func in &debug.functions {
            for local in &func.locals {
                vars.push(Variable {
                    name: local.name.clone(),
                    ty: local.ty.name.clone(),
                    size: local.ty.size as u64,
                    kind: VariableKind::Local {
                        function: func.name.clone(),
                        decl_line: local.decl_line,
                    },
                });
            }
        }
        Ok(vars)
    }

    pub(crate) fn debug(&self) -> Result<&DebugInfo> {
        let parsed = self.debug.get_or_init(|| {
            let file = object::File::parse(&*self.image).map_err(|e| e.to_string())?;
            dwarf::load(&file).map_err(|e| match e {
                Error::NoDebugInfo(msg) => msg,
                other => other.to_string(),
            })
        });
        parsed
            .as_ref()
            .map_err(|msg| Error::NoDebugInfo(msg.clone()))
    }

    /// Signature (return type, parameter types) of the function starting at
    /// `address`, when the debug information describes it.
    pub(crate) fn signature(
        &self,
        address: u64,
    ) -> Option<(
        Option<crate::value::ScalarType>,
        Vec<crate::value::ScalarType>,
    )> {
        let debug = self.debug().ok()?;
        let func = debug
            .functions
            .iter()
            .find(|f| f.ranges.iter().any(|&(begin, _)| begin == address))?;
        Some((func.ret.clone(), func.params.clone()))
    }

    /// The DWARF function record starting at `address`, when debug
    /// information is available and describes it. Used by
    /// [`crate::edit::FunctionEditor::recover`] to recover real variable
    /// names and types.
    pub(crate) fn find_dw_function(&self, address: u64) -> Option<&dwarf::DwFunction> {
        self.debug()
            .ok()?
            .functions
            .iter()
            .find(|f| f.ranges.iter().any(|&(begin, _)| begin == address))
    }

    pub(crate) fn endian(&self) -> Endian {
        self.info.endian
    }

    pub(crate) fn arch(&self) -> &Arch {
        &self.info.arch
    }

    // ------------------------------------------------------------------
    // Accès aux octets
    // ------------------------------------------------------------------

    /// Converts a virtual address to an offset in the file.
    ///
    /// Returns `None` for addresses outside the file-backed sections.
    pub fn vaddr_to_offset(&self, address: u64) -> Option<u64> {
        self.sections.iter().find_map(|s| {
            let base = s.file_offset?;
            (s.address != 0 && (s.address..s.address + s.size).contains(&address))
                .then(|| base + (address - s.address))
        })
    }

    pub(crate) fn slice(&self, offset: u64, len: u64) -> Result<&[u8]> {
        let len = usize::try_from(len).map_err(|_| Error::OutOfBounds {
            offset,
            length: len,
            image_len: self.image.len() as u64,
        })?;
        let range = checked_range(self.image.len(), offset, len)?;
        Ok(&self.image[range])
    }

    fn offset_of(&self, address: u64) -> Result<u64> {
        self.vaddr_to_offset(address).ok_or(Error::NotInFile {
            address,
            reason: "no file-backed section contains it; `.bss` only exists at run time".into(),
        })
    }

    /// Reads `len` bytes at a virtual address (committed contents, not pending edits).
    pub fn read_bytes(&self, address: u64, len: usize) -> Result<&[u8]> {
        self.slice(self.offset_of(address)?, len as u64)
    }

    /// Reads the pointer-sized value stored at `field_address` and resolves
    /// it to the virtual address it points at — needed for `&str`'s
    /// `data_ptr` and a C `char *`, where the pointer itself is stored
    /// *inside* a static but points somewhere else entirely (typically
    /// `.rodata`).
    ///
    /// A position-independent (PIE) build stores `0` there instead, to be
    /// filled in by the loader at run time; in that case the real target
    /// comes from the matching `R_*_RELATIVE` dynamic relocation recorded in
    /// the file instead. Anywhere else (a
    /// fixed-address build, or a format that stores the real address
    /// directly, such as PE and Mach-O) the stored value is already the
    /// answer.
    pub(crate) fn resolve_pointer(&self, field_address: u64) -> Result<u64> {
        let ptr_size = (self.info.bits / 8) as usize;
        let raw = self.read_bytes(field_address, ptr_size)?;
        let mut buf = [0u8; 8];
        match self.endian() {
            Endian::Little => buf[..ptr_size].copy_from_slice(raw),
            Endian::Big => buf[8 - ptr_size..].copy_from_slice(raw),
        }
        let direct = match self.endian() {
            Endian::Little => u64::from_le_bytes(buf),
            Endian::Big => u64::from_be_bytes(buf),
        };
        if direct != 0 && self.vaddr_to_offset(direct).is_some() {
            return Ok(direct);
        }
        if let Ok(idx) = self
            .relative_relocs
            .binary_search_by_key(&field_address, |&(place, _)| place)
        {
            return Ok(self.relative_relocs[idx].1);
        }
        Err(Error::NotInFile {
            address: field_address,
            reason: "pointer field is neither a direct, in-file address nor backed by a \
                     RELATIVE relocation entry"
                .into(),
        })
    }

    /// Queues the replacement of the bytes at a virtual address.
    pub fn patch_bytes(&mut self, address: u64, bytes: &[u8]) -> Result<&mut Self> {
        let offset = self.offset_of(address)?;
        self.push_patch(offset, Some(address), bytes.to_vec(), "raw bytes".into())?;
        Ok(self)
    }

    /// Queues the replacement of the bytes at a file offset.
    pub fn patch_file_bytes(&mut self, offset: u64, bytes: &[u8]) -> Result<&mut Self> {
        self.push_patch(offset, None, bytes.to_vec(), "raw bytes".into())?;
        Ok(self)
    }

    /// Queues the replacement of `len` bytes by `nop` instructions.
    pub fn nop(&mut self, address: u64, len: usize) -> Result<&mut Self> {
        let nops = code::nop_run(&self.info.arch, len)?;
        let offset = self.offset_of(address)?;
        self.push_patch(offset, Some(address), nops, format!("{len} bytes -> nop"))?;
        Ok(self)
    }

    /// Virtual addresses of every occurrence of `pattern` in the loaded sections.
    pub fn find_bytes(&self, pattern: &[u8]) -> Vec<u64> {
        if pattern.is_empty() {
            return Vec::new();
        }
        let mut hits = Vec::new();
        for section in self.loaded_sections() {
            let (base, data) = section;
            for pos in memchr::memmem::find_iter(data, pattern) {
                hits.push(base + pos as u64);
            }
        }
        hits
    }

    /// Finds a variable **by what it currently holds**, instead of by name.
    ///
    /// Works without any debug information, so it also works on a `release`
    /// build: give the value you expect (for example `Value::i32(10)` for
    /// `static LIMIT: i32 = 10;`), and every place in the loaded data that
    /// holds exactly those bytes comes back, together with its symbol name
    /// when the symbol table has one.
    ///
    /// Several places can share the same value — a genuinely coincidental
    /// match in another constant, or several variables initialised the same
    /// way. **Check `name` (or the surrounding section/address) before
    /// writing to a match**: poking every match blindly, instead of the one
    /// you meant, can corrupt unrelated data. A more distinctive value also
    /// narrows the search down. See also
    /// [`peek_i32`](Self::peek_i32) and friends to read a candidate back, and
    /// [`poke_i32`](Self::poke_i32) and friends to write to one directly.
    pub fn find_value(&self, value: impl Into<Value>) -> Vec<ValueMatch> {
        let value = value.into();
        let ty = value.own_type();
        let Ok(bytes) = value.encode(&ty, self.endian()) else {
            return Vec::new();
        };
        let mut matches = Vec::new();
        for (base, data) in self.data_sections() {
            for pos in memchr::memmem::find_iter(data, bytes.as_slice()) {
                let address = base + pos as u64;
                matches.push(ValueMatch {
                    address,
                    size: ty.size as u64,
                    name: self.name_at(address, ty.size as u64),
                });
            }
        }
        matches
    }

    /// Best-effort name for the variable occupying `[address, address+size)`,
    /// from the symbol table or, failing that, DWARF.
    fn name_at(&self, address: u64, size: u64) -> Option<String> {
        if let Some((name, _, _)) = self
            .data_symbols
            .iter()
            .find(|(_, a, s)| *a == address && *s == size)
        {
            return Some(name.clone());
        }
        self.debug()
            .ok()?
            .statics
            .iter()
            .find(|s| s.address == address)
            .map(|s| s.name.clone())
    }

    /// Queues the replacement of every occurrence of `old` by `new`
    /// (same length), in the loaded sections only. Returns the number of
    /// occurrences found.
    ///
    /// Typical use: changing a string literal. Choose a pattern long enough
    /// to be unique, since machine code is searched as well.
    pub fn replace_bytes(&mut self, old: &[u8], new: &[u8]) -> Result<usize> {
        if old.len() != new.len() {
            return Err(Error::SizeMismatch {
                expected: old.len(),
                got: new.len(),
            });
        }
        let hits = self.find_bytes(old);
        if hits.is_empty() {
            return Err(Error::not_found(
                "byte pattern",
                String::from_utf8_lossy(old).into_owned(),
            ));
        }
        for address in &hits {
            let offset = self.offset_of(*address)?;
            self.push_patch(
                offset,
                Some(*address),
                new.to_vec(),
                "replaced pattern".into(),
            )?;
        }
        Ok(hits.len())
    }

    /// Sections chargées en mémoire et présentes dans le fichier, avec leur
    /// adresse virtuelle de départ.
    fn loaded_sections(&self) -> impl Iterator<Item = (u64, &[u8])> {
        self.sections.iter().filter_map(move |s| {
            let offset = s.file_offset?;
            if s.address == 0 {
                return None;
            }
            self.slice(offset, s.size)
                .ok()
                .map(|data| (s.address, data))
        })
    }

    /// Comme [`loaded_sections`](Self::loaded_sections), restreint aux
    /// sections qui contiennent des *données de programme* (`.data`,
    /// `.rodata`, `.data.rel.ro`). Exclut le code, les tables de relogement,
    /// les métadonnées de déroulement d'exception (`.eh_frame*`) et le reste :
    /// une recherche par contenu n'a aucune raison de tomber dessus, et y
    /// trouver une correspondance ne serait qu'une coïncidence d'octets.
    fn data_sections(&self) -> impl Iterator<Item = (u64, &[u8])> {
        const NAMES: [&str; 3] = [".data", ".rodata", ".data.rel.ro"];
        self.sections.iter().filter_map(move |s| {
            if !NAMES.contains(&s.name.as_str()) || s.address == 0 {
                return None;
            }
            let offset = s.file_offset?;
            self.slice(offset, s.size)
                .ok()
                .map(|data| (s.address, data))
        })
    }

    // ------------------------------------------------------------------
    // Fonctions
    // ------------------------------------------------------------------

    /// Looks a function up by name and returns an editor for it.
    ///
    /// The name can be the full path (`demo::compute`), its last segments
    /// (`compute`) or the raw symbol. An error lists the candidates when the
    /// name is ambiguous.
    pub fn function(&mut self, name: &str) -> Result<FunctionEditor<'_>> {
        let function = self.find_function(name)?.clone();
        Ok(FunctionEditor::new(self, function))
    }

    pub(crate) fn find_function(&self, query: &str) -> Result<&Function> {
        let exact: Vec<&Function> = self
            .functions
            .iter()
            .filter(|f| f.name == query || f.mangled == query)
            .collect();
        if let Some(found) = single("function", query, exact, |f| f.name.clone())? {
            return Ok(found);
        }
        let suffix = format!("::{query}");
        let partial: Vec<&Function> = self
            .functions
            .iter()
            .filter(|f| f.name.ends_with(&suffix))
            .collect();
        if let Some(found) = single("function", query, partial, |f| f.name.clone())? {
            return Ok(found);
        }
        if let Ok(debug) = self.debug() {
            let hit = debug
                .inlined_only
                .iter()
                .find(|name| name.as_str() == query || name.ends_with(&suffix));
            if let Some(name) = hit {
                return Err(Error::Inlined { name: name.clone() });
            }
        }
        Err(Error::not_found("function", query))
    }

    // ------------------------------------------------------------------
    // Variables
    // ------------------------------------------------------------------

    fn find_static(&self, query: &str) -> Result<&DwStatic> {
        let debug = self.debug()?;
        let exact: Vec<&DwStatic> = debug.statics.iter().filter(|s| s.name == query).collect();
        if let Some(found) = single("static", query, exact, |s| s.name.clone())? {
            return Ok(found);
        }
        let suffix = format!("::{query}");
        let partial: Vec<&DwStatic> = debug
            .statics
            .iter()
            .filter(|s| s.name.ends_with(&suffix))
            .collect();
        single("static", query, partial, |s| s.name.clone())?
            .ok_or_else(|| Error::not_found("static", query))
    }

    fn static_offset(&self, st: &DwStatic) -> Result<u64> {
        self.vaddr_to_offset(st.address).ok_or_else(|| Error::NotInFile {
            address: st.address,
            reason: format!(
                "`{}` is not stored in the file (zero-initialised `.bss` data only exists at run time)",
                st.name
            ),
        })
    }

    /// Raw bytes of a `static`, as stored in the file.
    pub fn static_bytes(&self, name: &str) -> Result<&[u8]> {
        let st = self.find_static(name)?;
        self.slice(self.static_offset(st)?, st.ty.size as u64)
    }

    /// Current value of a scalar `static`, as stored in the file.
    pub fn static_value(&self, name: &str) -> Result<Value> {
        let st = self.find_static(name)?;
        let bytes = self.slice(self.static_offset(st)?, st.ty.size as u64)?;
        Value::decode(bytes, &st.ty, self.endian())
    }

    /// Queues a new value for a scalar `static`.
    ///
    /// The value is encoded with the width and signedness of the variable, so
    /// `set_static("LIMIT", 2u8)` on an `i32` stores `02 00 00 00`. Values
    /// that do not fit are refused.
    pub fn set_static(&mut self, name: &str, value: impl Into<Value>) -> Result<&mut Self> {
        let value = value.into();
        let st = self.find_static(name)?.clone();
        let bytes = value.encode(&st.ty, self.endian())?;
        let offset = self.static_offset(&st)?;
        let before = self
            .static_value(name)
            .map_or_else(|_| "?".to_string(), |v| v.to_string());
        self.push_patch(
            offset,
            Some(st.address),
            bytes,
            format!("static {}: {} = {before} -> {value}", st.name, st.ty.name),
        )?;
        Ok(self)
    }

    /// Queues new raw contents for a `static` of any type (arrays, structs...).
    pub fn set_static_bytes(&mut self, name: &str, bytes: &[u8]) -> Result<&mut Self> {
        let st = self.find_static(name)?.clone();
        if bytes.len() != st.ty.size {
            return Err(Error::SizeMismatch {
                expected: st.ty.size,
                got: bytes.len(),
            });
        }
        let offset = self.static_offset(&st)?;
        self.push_patch(
            offset,
            Some(st.address),
            bytes.to_vec(),
            format!("static {}: {}", st.name, st.ty.name),
        )?;
        Ok(self)
    }

    /// How a string-shaped static is actually stored, decided from its
    /// DWARF type name (see `dwarf::type_at`): either Rust's `&str` (a fat
    /// pointer — `data_ptr` then `length`, each pointer-sized) or a C/C++
    /// `char *` / `const char *` (a single pointer to NUL-terminated bytes).
    fn string_layout(&self, st: &DwStatic) -> Result<StringLayout> {
        let ptr_size = (self.info.bits / 8) as u64;
        match st.ty.name.as_str() {
            "&str" if st.ty.size as u64 == ptr_size * 2 => Ok(StringLayout::RustSlice),
            "*char" if st.ty.size as u64 == ptr_size => Ok(StringLayout::CString),
            _ => Err(Error::TypeMismatch {
                target: st.ty.name.clone(),
                expected: "a Rust `&str` or a C `char *`",
                got: "a different type",
            }),
        }
    }

    /// Current contents of a string-shaped `static`: a Rust `&str` or a C
    /// `char *` / `const char *`. See [`set_string`](Self::set_string) for
    /// what can be written back.
    pub fn string_static(&self, name: &str) -> Result<String> {
        let st = self.find_static(name)?.clone();
        let (bytes, _) = self.read_string_bytes(&st)?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    /// Reads the current string bytes (without any terminator) and, for a
    /// Rust `&str`, the address of its `length` field (`None` for a C
    /// string, which has no separate length).
    fn read_string_bytes(&self, st: &DwStatic) -> Result<(&[u8], Option<u64>)> {
        let ptr_size = (self.info.bits / 8) as u64;
        match self.string_layout(st)? {
            StringLayout::RustSlice => {
                let target = self.resolve_pointer(st.address)?;
                let length_field = st.address + ptr_size;
                let raw = self.read_bytes(length_field, ptr_size as usize)?;
                let mut buf = [0u8; 8];
                match self.endian() {
                    Endian::Little => buf[..ptr_size as usize].copy_from_slice(raw),
                    Endian::Big => buf[8 - ptr_size as usize..].copy_from_slice(raw),
                }
                let length = match self.endian() {
                    Endian::Little => u64::from_le_bytes(buf),
                    Endian::Big => u64::from_be_bytes(buf),
                };
                Ok((
                    self.read_bytes(target, length as usize)?,
                    Some(length_field),
                ))
            }
            StringLayout::CString => {
                let target = self.resolve_pointer(st.address)?;
                let offset = self.offset_of(target)?;
                let rest = self.slice(offset, self.image.len() as u64 - offset)?;
                let len = memchr::memchr(0, rest).ok_or_else(|| Error::NotInFile {
                    address: target,
                    reason: "no NUL terminator found for this C string within the file".into(),
                })?;
                Ok((&rest[..len], None))
            }
        }
    }

    /// Queues a new value for a string-shaped `static`: a Rust `&str` or a
    /// C `char *` / `const char *`, whichever `name` turns out to be.
    ///
    /// Same-size-or-shorter only, like every other ruwrite edit: the new
    /// string's bytes replace the old ones in place (`.rodata`, usually), so
    /// it must fit in the space the old one occupied. A Rust `&str` also
    /// gets its `length` field updated to match (still just a same-size
    /// integer rewrite); a C string is simply re-terminated with `\0` at its
    /// new, possibly shorter, length.
    pub fn set_string(&mut self, name: &str, new_value: &str) -> Result<&mut Self> {
        let st = self.find_static(name)?.clone();
        let ptr_size = (self.info.bits / 8) as usize;
        let layout = self.string_layout(&st)?;
        let (old_bytes, length_field) = self.read_string_bytes(&st)?;
        let old = String::from_utf8_lossy(old_bytes).into_owned();
        let capacity = old_bytes.len();
        let new_bytes = new_value.as_bytes();
        if new_bytes.len() > capacity {
            return Err(Error::ValueOutOfRange {
                value: format!("{new_value:?} ({} bytes)", new_bytes.len()),
                target: format!("{capacity}-byte slot (cannot grow a string in place)"),
            });
        }
        let target = self.resolve_pointer(st.address)?;
        let target_offset = self.offset_of(target)?;

        if let Some(length_field) = length_field {
            let mut le = (new_bytes.len() as u64).to_le_bytes()[..ptr_size].to_vec();
            if self.endian() == Endian::Big {
                le.reverse();
            }
            let field_offset = self.offset_of(length_field)?;
            self.push_patch(
                field_offset,
                Some(length_field),
                le,
                format!(
                    "static {}: length {capacity} -> {}",
                    st.name,
                    new_bytes.len()
                ),
            )?;
        }

        let mut written = new_bytes.to_vec();
        if matches!(layout, StringLayout::CString) {
            written.push(0);
        }
        self.push_patch(
            target_offset,
            Some(target),
            written,
            format!("static {}: {old:?} -> {new_value:?}", st.name),
        )?;
        Ok(self)
    }

    /// Current variant of a fieldless (C-like) `static` enum — Rust's `enum
    /// Color { Red, Green }` or a C/C++ `enum`/`enum class` — by name.
    ///
    /// Fails with [`Error::Parse`] if the stored discriminant isn't any of
    /// the enum's known variants (a corrupt or already-tampered-with file,
    /// or a case `#[non_exhaustive]` — or its C/C++ equivalent, no
    /// equivalent at all — added after this build's debug info was read).
    pub fn enum_static(&self, name: &str) -> Result<String> {
        let st = self.find_static(name)?.clone();
        let variants = self.enum_variants(&st)?;
        let current = self.discriminant_of(&st)?;
        variants
            .iter()
            .find(|v| v.value == current)
            .map(|v| v.name.clone())
            .ok_or_else(|| {
                Error::Parse(format!(
                    "`{}` holds {current}, which isn't any of its known variants ({})",
                    st.name,
                    variants
                        .iter()
                        .map(|v| v.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })
    }

    /// Queues a new variant for a fieldless (C-like) `static` enum — Rust's
    /// `enum Color { Red, Green }` or a C/C++ `enum`/`enum class`.
    ///
    /// Only ever writes a discriminant that's actually one of the enum's own
    /// named variants, by name — unlike `set_static`, which would happily
    /// accept any in-range integer, including one no variant has, making
    /// every later read of this `static` as its Rust (or C++ `enum class`)
    /// type undefined behaviour.
    pub fn set_enum(&mut self, name: &str, variant: &str) -> Result<&mut Self> {
        let st = self.find_static(name)?.clone();
        let variants = self.enum_variants(&st)?;
        let Some(new) = variants.iter().find(|v| v.name == variant) else {
            return Err(Error::NotFound {
                kind: "variant",
                name: format!(
                    "{variant} (known: {})",
                    variants
                        .iter()
                        .map(|v| v.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            });
        };
        let current = self.discriminant_of(&st)?;
        let bytes = Value::from(new.value as i64)
            .encode(&signed_of(st.ty.size), self.endian())
            .map_err(|_| Error::ValueOutOfRange {
                value: new.value.to_string(),
                target: format!("{}-byte discriminant", st.ty.size),
            })?;
        self.push_patch(
            self.static_offset(&st)?,
            Some(st.address),
            bytes,
            format!(
                "static {}: {current} -> {} ({})",
                st.name, new.value, new.name
            ),
        )?;
        Ok(self)
    }

    /// Every named value `st` can hold, failing if it isn't actually an enum.
    fn enum_variants(&self, st: &DwStatic) -> Result<Vec<crate::value::EnumVariant>> {
        if st.ty.variants.is_empty() {
            return Err(Error::TypeMismatch {
                target: st.ty.name.clone(),
                expected: "a fieldless enum",
                got: "a different type",
            });
        }
        Ok(st.ty.variants.clone())
    }

    /// Current raw discriminant of an enum `static`, as a plain integer —
    /// widened to `i128` so it reads correctly whatever the underlying
    /// type's own width and signedness are.
    fn discriminant_of(&self, st: &DwStatic) -> Result<i128> {
        self.read_discriminant(self.static_offset(st)?, st.ty.size)
    }

    /// Reads a `size`-byte integer at `address` and sign-extends it to
    /// `i128` — shared by a fieldless enum's own discriminant (the whole
    /// `static`) and a data-carrying enum's (one field within it).
    fn read_discriminant(&self, address: u64, size: usize) -> Result<i128> {
        let bytes = self.slice(address, size as u64)?;
        let mut le = bytes.to_vec();
        if self.endian() == Endian::Big {
            le.reverse();
        }
        let mut buf = [0u8; 16];
        buf[..le.len()].copy_from_slice(&le);
        // Sign-extend from the discriminant's own width: a negative C enum
        // value (allowed, unlike Rust's usually-unsigned layout) must read
        // back negative, not as a huge positive number.
        let shift = (16 - le.len()) * 8;
        Ok((i128::from_le_bytes(buf) << shift) >> shift)
    }

    /// Every element of a fixed-size array `static` (`[T; N]`), decoded
    /// element-by-element as `T` — scalar element types only (`bool`,
    /// an integer, a float or `char`; not nested arrays, structs or
    /// enums). Use `set_array_element` to rewrite one of them.
    pub fn array_static(&self, name: &str) -> Result<Vec<Value>> {
        let st = self.find_static(name)?.clone();
        let element = self.array_element(&st)?;
        let bytes = self.slice(self.static_offset(&st)?, st.ty.size as u64)?;
        bytes
            .chunks_exact(element.size)
            .map(|chunk| Value::decode(chunk, element, self.endian()))
            .collect()
    }

    /// Queues a new value for one element of a fixed-size array `static`
    /// (`[T; N]`), by index — same width and category as every other
    /// element (`T` itself), checked the same way `set_static` checks a
    /// plain scalar.
    pub fn set_array_element(
        &mut self,
        name: &str,
        index: usize,
        value: Value,
    ) -> Result<&mut Self> {
        let st = self.find_static(name)?.clone();
        let element = self.array_element(&st)?.clone();
        let count = st.ty.size / element.size;
        if index >= count {
            return Err(Error::ValueOutOfRange {
                value: index.to_string(),
                target: format!("index into a {count}-element array"),
            });
        }
        let old = Value::decode(
            self.slice(
                self.static_offset(&st)? + (index * element.size) as u64,
                element.size as u64,
            )?,
            &element,
            self.endian(),
        )?;
        let bytes = value.encode(&element, self.endian())?;
        let offset = self.static_offset(&st)? + (index * element.size) as u64;
        let address = st.address + (index * element.size) as u64;
        self.push_patch(
            offset,
            Some(address),
            bytes,
            format!("static {}[{index}]: {old} -> {value}", st.name),
        )?;
        Ok(self)
    }

    /// `st`'s element type, failing if it isn't actually a fixed-size array.
    fn array_element<'s>(&self, st: &'s DwStatic) -> Result<&'s ScalarType> {
        st.ty.element.as_deref().ok_or_else(|| Error::TypeMismatch {
            target: st.ty.name.clone(),
            expected: "a fixed-size array",
            got: "a different type",
        })
    }

    /// Every scalar field of one element of a fixed-size array of structs
    /// (`static GRID: [Point; 4]`), by index — same scalar-only, bitfield-
    /// skipping rules as [`Self::struct_static`], applied to `GRID[index]`
    /// instead of to a whole struct `static`.
    pub fn array_element_fields(&self, name: &str, index: usize) -> Result<Vec<(String, Value)>> {
        let st = self.find_static(name)?.clone();
        let element = self.array_element(&st)?.clone();
        let count = st.ty.size / element.size;
        if index >= count {
            return Err(Error::ValueOutOfRange {
                value: index.to_string(),
                target: format!("index into a {count}-element array"),
            });
        }
        if element.fields.is_empty() {
            return Err(Error::TypeMismatch {
                target: element.name.clone(),
                expected: "an array of structs, classes or unions",
                got: "a different element type",
            });
        }
        let base = self.static_offset(&st)? + (index * element.size) as u64;
        element
            .fields
            .iter()
            .filter(|field| field.ty.class != Class::Other && field.bits.is_none())
            .map(|field| {
                let bytes = self.slice(base + field.offset as u64, field.ty.size as u64)?;
                let value = Value::decode(bytes, &field.ty, self.endian())?;
                Ok((field.name.clone(), value))
            })
            .collect()
    }

    /// Queues a new value for one scalar field of one element of a
    /// fixed-size array of structs (`GRID[index].field`) — same checks as
    /// [`Self::set_struct_field`], applied to that one array element.
    pub fn set_array_element_field(
        &mut self,
        name: &str,
        index: usize,
        field: &str,
        value: impl Into<Value>,
    ) -> Result<&mut Self> {
        let value = value.into();
        let st = self.find_static(name)?.clone();
        let element = self.array_element(&st)?.clone();
        let count = st.ty.size / element.size;
        if index >= count {
            return Err(Error::ValueOutOfRange {
                value: index.to_string(),
                target: format!("index into a {count}-element array"),
            });
        }
        if element.fields.is_empty() {
            return Err(Error::TypeMismatch {
                target: element.name.clone(),
                expected: "an array of structs, classes or unions",
                got: "a different element type",
            });
        }
        let target = element
            .fields
            .iter()
            .find(|f| f.name == field)
            .ok_or_else(|| Error::NotFound {
                kind: "field",
                name: format!(
                    "{field} (known: {})",
                    element
                        .fields
                        .iter()
                        .map(|f| f.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            })?
            .clone();
        if target.bits.is_some() {
            return Err(Error::TypeMismatch {
                target: format!("{}[{index}].{field}", st.name),
                expected: "a byte-aligned field (bitfields in array elements aren't supported)",
                got: "a bitfield",
            });
        }
        let base = self.static_offset(&st)? + (index * element.size) as u64;
        let old = Value::decode(
            self.slice(base + target.offset as u64, target.ty.size as u64)?,
            &target.ty,
            self.endian(),
        )?;
        let bytes = value.encode(&target.ty, self.endian())?;
        self.push_patch(
            base + target.offset as u64,
            Some(st.address + (index * element.size) as u64 + target.offset as u64),
            bytes,
            format!("static {}[{index}].{field}: {old} -> {value}", st.name),
        )?;
        Ok(self)
    }

    /// `st`'s `Vec<T>` layout, failing if it wasn't recognised as one — see
    /// [`crate::value::ScalarType::vec`]'s own docs for exactly what that
    /// excludes (an unrecognised internal layout, or a non-scalar element).
    fn vec_layout<'s>(&self, st: &'s DwStatic) -> Result<&'s crate::value::VecLayout> {
        st.ty.vec.as_deref().ok_or_else(|| Error::TypeMismatch {
            target: st.ty.name.clone(),
            expected: "a Vec<T> whose internal layout is recognised and whose element is a scalar",
            got: "a different type",
        })
    }

    /// Decodes `bytes` (a run of `element.size`-byte chunks, back to back)
    /// as one `Value` per element — shared by `vec_static` and
    /// `vec_static_live`, which differ only in where `bytes` comes from.
    fn decode_vec_elements(&self, bytes: &[u8], element: &ScalarType) -> Result<Vec<Value>> {
        bytes
            .chunks_exact(element.size)
            .map(|chunk| Value::decode(chunk, element, self.endian()))
            .collect()
    }

    /// Reads a `width`-byte (4 on a 32-bit target, 8 on 64-bit) unsigned
    /// integer out of the front of `bytes`, respecting this executable's
    /// endianness — used for a `Vec`'s own `len` and heap-data pointer,
    /// which are read as plain addresses/counts, not through `Value::decode`
    /// (neither is really a "value" of the `Vec`'s own scalar type).
    fn read_width(&self, bytes: &[u8], width: usize) -> u64 {
        let mut buf = [0u8; 8];
        match self.endian() {
            Endian::Little => {
                buf[..width].copy_from_slice(&bytes[..width]);
                u64::from_le_bytes(buf)
            }
            Endian::Big => {
                buf[8 - width..].copy_from_slice(&bytes[..width]);
                u64::from_be_bytes(buf)
            }
        }
    }

    /// Every element of a Rust `Vec<T>` `static`, read straight from the
    /// compiled file — not from a running process. Since a `Vec` can only
    /// be populated at runtime (there's no stable `const` way to push into
    /// one), this is almost always empty (`len == 0`) for any `static`
    /// found this way: a correct answer, just rarely an interesting one.
    /// Use [`Self::vec_static_live`] to read one actually populated during
    /// a run.
    pub fn vec_static(&self, name: &str) -> Result<Vec<Value>> {
        let st = self.find_static(name)?.clone();
        let layout = self.vec_layout(&st)?.clone();
        let header = self.static_bytes(name)?;
        let len = self.read_width(&header[layout.len_offset..], layout.width) as usize;
        if len == 0 {
            return Ok(Vec::new());
        }
        let ptr = self.read_width(&header[layout.ptr_offset..], layout.width);
        let bytes = self
            .read_bytes(ptr, len * layout.element.size)
            .map_err(|_| Error::NotInFile {
                address: ptr,
                reason: format!(
                    "`{}`'s heap data only exists once the process has actually run (it's \
                     allocated, not part of the compiled file); use `vec_static_live` to read \
                     it from a running process instead",
                    st.name
                ),
            })?;
        self.decode_vec_elements(bytes, &layout.element)
    }

    /// Every element of a Rust `Vec<T>` `static`, read from the live memory
    /// of process `pid` — which must be running this same executable — the
    /// only way to see one actually populated at runtime, since a `Vec`'s
    /// contents live on the heap, never in the compiled file itself.
    pub fn vec_static_live(&self, pid: u32, name: &str) -> Result<Vec<Value>> {
        let st = self.find_static(name)?.clone();
        let layout = self.vec_layout(&st)?.clone();
        let header = live::read_static(&self.image, pid, st.address, st.ty.size)?;
        let len = self.read_width(&header[layout.len_offset..], layout.width) as usize;
        if len == 0 {
            return Ok(Vec::new());
        }
        let ptr = self.read_width(&header[layout.ptr_offset..], layout.width);
        let bytes = live::read_absolute(pid, ptr, len * layout.element.size)?;
        self.decode_vec_elements(&bytes, &layout.element)
    }

    /// Every field of a struct, class or union `static`, in declaration
    /// order — scalar fields only (`bool`, an integer, a float or `char`;
    /// not a nested struct, array or enum). Use `set_struct_field` to
    /// rewrite one of them.
    pub fn struct_static(&self, name: &str) -> Result<Vec<(String, Value)>> {
        let st = self.find_static(name)?.clone();
        if st.ty.fields.is_empty() {
            return Err(Error::TypeMismatch {
                target: st.ty.name.clone(),
                expected: "a struct, class or union",
                got: "a different type",
            });
        }
        let base = self.static_offset(&st)?;
        // A non-scalar field (a nested struct, array or enum) is skipped
        // rather than guessed at: `Value` only ever represents one scalar,
        // and `set_struct_field` already refuses to write such a field (see
        // `struct_field`), so there is nothing useful to decode it into. A
        // bitfield is skipped the same way: its bits sit inside a storage
        // unit it shares with its siblings, so decoding `field.ty`'s full
        // width at `field.offset` would read those too. Use
        // `struct_bitfield`/`set_struct_bitfield` for it instead.
        st.ty
            .fields
            .iter()
            .filter(|field| field.ty.class != Class::Other && field.bits.is_none())
            .map(|field| {
                let bytes = self.slice(base + field.offset as u64, field.ty.size as u64)?;
                let value = Value::decode(bytes, &field.ty, self.endian())?;
                Ok((field.name.clone(), value))
            })
            .collect()
    }

    /// Queues a new value for one field of a struct, class or union `static`,
    /// by name — same width and category as that field's own declared type,
    /// checked the same way `set_static` checks a plain scalar.
    pub fn set_struct_field(
        &mut self,
        name: &str,
        field: &str,
        value: impl Into<Value>,
    ) -> Result<&mut Self> {
        let value = value.into();
        let st = self.find_static(name)?.clone();
        let target = self.struct_field(&st, field)?.clone();
        if target.bits.is_some() {
            return Err(Error::TypeMismatch {
                target: format!("{}.{field}", st.name),
                expected: "a byte-aligned field (use set_struct_bitfield for a bitfield)",
                got: "a bitfield",
            });
        }
        let base = self.static_offset(&st)?;
        let old = Value::decode(
            self.slice(base + target.offset as u64, target.ty.size as u64)?,
            &target.ty,
            self.endian(),
        )?;
        let bytes = value.encode(&target.ty, self.endian())?;
        self.push_patch(
            base + target.offset as u64,
            Some(st.address + target.offset as u64),
            bytes,
            format!("static {}.{field}: {old} -> {value}", st.name),
        )?;
        Ok(self)
    }

    /// `st`'s field named `field`, failing if `st` isn't a struct/class/union
    /// or has no field of that name.
    fn struct_field<'s>(
        &self,
        st: &'s DwStatic,
        field: &str,
    ) -> Result<&'s crate::value::StructField> {
        if st.ty.fields.is_empty() {
            return Err(Error::TypeMismatch {
                target: st.ty.name.clone(),
                expected: "a struct, class or union",
                got: "a different type",
            });
        }
        st.ty
            .fields
            .iter()
            .find(|f| f.name == field)
            .ok_or_else(|| Error::NotFound {
                kind: "field",
                name: format!(
                    "{field} (known: {})",
                    st.ty
                        .fields
                        .iter()
                        .map(|f| f.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            })
    }

    /// Reads a bitfield member of a struct/class/union `static` (`int x : 3;`),
    /// sign-extended to `i128` if its underlying type is signed, otherwise
    /// returned as the plain unsigned bit pattern.
    pub fn struct_bitfield(&self, name: &str, field: &str) -> Result<i128> {
        let st = self.find_static(name)?.clone();
        let (target, bits) = self.bitfield(&st, field)?;
        let base = self.static_offset(&st)?;
        let span = bitfield_span(bits);
        let bytes = self.slice(base + span.byte_offset as u64, span.len as u64)?;
        let raw = extract_bits(
            bytes,
            bits.bit_offset - span.byte_offset as u32 * 8,
            bits.bit_size,
        );
        Ok(if target.ty.class == Class::Signed {
            sign_extend(raw, bits.bit_size)
        } else {
            raw as i128
        })
    }

    /// Queues a new value for a bitfield member of a struct/class/union
    /// `static`, after checking it fits in the field's own bit width (signed
    /// or unsigned, matching the underlying type, same as `set_enum`'s
    /// discriminant check). Read-modify-write: every other bit sharing the
    /// same storage, including sibling bitfields, is left exactly as it was.
    pub fn set_struct_bitfield(
        &mut self,
        name: &str,
        field: &str,
        value: i128,
    ) -> Result<&mut Self> {
        let st = self.find_static(name)?.clone();
        let (target, bits) = self.bitfield(&st, field)?;
        let signed = target.ty.class == Class::Signed;
        let (lo, hi) = bit_range(bits.bit_size, signed);
        if value < lo || value > hi {
            return Err(Error::ValueOutOfRange {
                value: value.to_string(),
                target: format!(
                    "{}.{field} ({} bits, {})",
                    st.name,
                    bits.bit_size,
                    if signed { "signed" } else { "unsigned" }
                ),
            });
        }
        let base = self.static_offset(&st)?;
        let span = bitfield_span(bits);
        let address = base + span.byte_offset as u64;
        let old_bytes = self.slice(address, span.len as u64)?.to_vec();
        let old = self.struct_bitfield(name, field)?;
        let mut new_bytes = old_bytes.clone();
        write_bits(
            &mut new_bytes,
            bits.bit_offset - span.byte_offset as u32 * 8,
            bits.bit_size,
            value as u128,
        );
        self.push_patch(
            address,
            Some(st.address + span.byte_offset as u64),
            new_bytes,
            format!("static {}.{field}: {old} -> {value}", st.name),
        )?;
        Ok(self)
    }

    /// `st`'s field named `field`, together with its bit position, failing
    /// if `st` has no such field or it isn't a bitfield.
    fn bitfield<'s>(
        &self,
        st: &'s DwStatic,
        field: &str,
    ) -> Result<(&'s crate::value::StructField, crate::value::BitField)> {
        let target = self.struct_field(st, field)?;
        target
            .bits
            .map(|b| (target, b))
            .ok_or_else(|| Error::TypeMismatch {
                target: format!("{}.{field}", st.name),
                expected: "a bitfield (use set_struct_field for a byte-aligned field)",
                got: "a byte-aligned field",
            })
    }

    /// The currently active variant's own name of a data-carrying Rust enum
    /// `static` (`enum Msg { Quit, Move { x: i32, y: i32 }, Write(i32) }`) —
    /// which of its variants is the one actually stored right now.
    pub fn enum_variant_name(&self, name: &str) -> Result<String> {
        let st = self.find_static(name)?.clone();
        Ok(self.active_variant(&st)?.0.name.clone())
    }

    /// Every scalar field of the currently active variant of a
    /// data-carrying enum `static`, alongside that variant's own name — a
    /// fieldless variant (`Quit` above) simply comes back with an empty
    /// field list. Like `struct_static`, a field that is itself a nested
    /// struct/array/enum is left out rather than guessed at.
    pub fn enum_data_static(&self, name: &str) -> Result<(String, Vec<(String, Value)>)> {
        let st = self.find_static(name)?.clone();
        let (variant, base) = self.active_variant(&st)?;
        let fields = variant
            .fields
            .iter()
            .filter(|field| field.ty.class != Class::Other && field.bits.is_none())
            .map(|field| {
                let bytes = self.slice(base + field.offset as u64, field.ty.size as u64)?;
                let value = Value::decode(bytes, &field.ty, self.endian())?;
                Ok((field.name.clone(), value))
            })
            .collect::<Result<_>>()?;
        Ok((variant.name.clone(), fields))
    }

    /// Queues a new value for one field of the currently active variant of
    /// a data-carrying enum `static`, by name. Only ever rewrites a field
    /// of whichever variant is already stored — there's no way to switch
    /// which variant is active this way, since that would also mean the
    /// other fields need a value and the discriminant needs rewriting too;
    /// `set_static_bytes` is the tool for replacing a whole enum value,
    /// variant and all.
    pub fn set_enum_variant_field(
        &mut self,
        name: &str,
        field: &str,
        value: impl Into<Value>,
    ) -> Result<&mut Self> {
        let value = value.into();
        let st = self.find_static(name)?.clone();
        let (variant, base) = self.active_variant(&st)?;
        let variant_name = variant.name.clone();
        let target = variant
            .fields
            .iter()
            .find(|f| f.name == field)
            .cloned()
            .ok_or_else(|| Error::NotFound {
                kind: "field",
                name: format!(
                    "{field} (known: {})",
                    variant
                        .fields
                        .iter()
                        .map(|f| f.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            })?;
        if target.bits.is_some() {
            return Err(Error::TypeMismatch {
                target: format!("{}::{variant_name}.{field}", st.name),
                expected: "a byte-aligned field",
                got: "a bitfield",
            });
        }
        let address = base + target.offset as u64;
        let old = Value::decode(
            self.slice(address, target.ty.size as u64)?,
            &target.ty,
            self.endian(),
        )?;
        let bytes = value.encode(&target.ty, self.endian())?;
        self.push_patch(
            address,
            Some(st.address + target.offset as u64),
            bytes,
            format!(
                "static {}::{variant_name}.{field}: {old} -> {value}",
                st.name
            ),
        )?;
        Ok(self)
    }

    /// The currently active variant of a data-carrying enum `static`,
    /// together with the enum's own base address (every field offset
    /// inside the variant is already relative to it, same as a plain
    /// struct's). Fails if `st` isn't a data-carrying enum, or its current
    /// discriminant doesn't match any known variant (shouldn't happen with
    /// a well-formed binary, but a corrupted one or a bug elsewhere could
    /// produce it).
    fn active_variant<'s>(&self, st: &'s DwStatic) -> Result<(&'s crate::value::DataVariant, u64)> {
        let data_enum = st
            .ty
            .data_enum
            .as_deref()
            .ok_or_else(|| Error::TypeMismatch {
                target: st.ty.name.clone(),
                expected: "a data-carrying enum",
                got: "a different type",
            })?;
        let base = self.static_offset(st)?;
        let current = self.read_discriminant(
            base + data_enum.discriminant_offset as u64,
            data_enum.discriminant.size,
        )?;
        let variant = data_enum
            .variants
            .iter()
            .find(|v| v.discr_value == current)
            .ok_or_else(|| {
                Error::Parse(format!(
                    "`{}` holds discriminant {current}, which isn't any of its known variants ({})",
                    st.name,
                    data_enum
                        .variants
                        .iter()
                        .map(|v| v.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?;
        Ok((variant, base))
    }

    /// Whether `name`'s own static is a data-carrying enum (so a field
    /// access on it means `enum_data_static`/`set_enum_variant_field`) or a
    /// plain struct/class/union (so it means `struct_static`/
    /// `set_struct_field`) — the one piece of type-shape dispatch
    /// `get_path`/`set_path` need that doesn't already live on `DwStatic`
    /// in an immediately reusable form.
    fn is_data_enum(&self, name: &str) -> Result<bool> {
        Ok(self.find_static(name)?.ty.data_enum.is_some())
    }

    /// Reads whatever a small path expression names: `"NAME"` (a scalar
    /// `static`), `"NAME.field"` (a field of a struct, class, union or
    /// data-carrying enum `static`), `"NAME[i]"` (an element of a
    /// fixed-size array `static`, by index) or `"NAME[i].field"` (a field
    /// of one element of an array of structs). Dispatches to whichever of
    /// [`Self::static_value`], [`Self::struct_static`],
    /// [`Self::enum_data_static`], [`Self::array_static`] or
    /// [`Self::array_element_fields`] actually fits `NAME`'s real shape, so
    /// generic code — a config-driven list of `(path, value)` edits, say —
    /// doesn't need to already know which one applies.
    ///
    /// A bitfield isn't reachable through this syntax yet (use
    /// [`Self::struct_bitfield`] directly for one), and a path deeper than
    /// one field or one array index past the `static`'s own name is
    /// refused (`Error::Parse`) rather than silently stopping short of
    /// what it asked for.
    pub fn get_path(&self, path: &str) -> Result<Value> {
        let (name, segments) = path::parse(path)?;
        let not_found = |field: &str| Error::NotFound {
            kind: "field",
            name: field.to_string(),
        };
        match segments.as_slice() {
            [] => self.static_value(&name),
            [Segment::Field(field)] => {
                let fields = if self.is_data_enum(&name)? {
                    self.enum_data_static(&name)?.1
                } else {
                    self.struct_static(&name)?
                };
                fields
                    .into_iter()
                    .find(|(n, _)| n == field)
                    .map(|(_, v)| v)
                    .ok_or_else(|| not_found(field))
            }
            [Segment::Index(i)] => {
                let values = self.array_static(&name)?;
                let count = values.len();
                values.into_iter().nth(*i).ok_or(Error::ValueOutOfRange {
                    value: i.to_string(),
                    target: format!("index into `{name}`, a {count}-element array"),
                })
            }
            [Segment::Index(i), Segment::Field(field)] => self
                .array_element_fields(&name, *i)?
                .into_iter()
                .find(|(n, _)| n == field)
                .map(|(_, v)| v)
                .ok_or_else(|| not_found(field)),
            _ => Err(too_deep(path)),
        }
    }

    /// The write counterpart of [`Self::get_path`] — same syntax, same
    /// dispatch, this time onto [`Self::set_static`],
    /// [`Self::set_struct_field`], [`Self::set_enum_variant_field`],
    /// [`Self::set_array_element`] or [`Self::set_array_element_field`].
    pub fn set_path(&mut self, path: &str, value: impl Into<Value>) -> Result<&mut Self> {
        let value = value.into();
        let (name, segments) = path::parse(path)?;
        match segments.as_slice() {
            [] => {
                self.set_static(&name, value)?;
            }
            [Segment::Field(field)] => {
                if self.is_data_enum(&name)? {
                    self.set_enum_variant_field(&name, field, value)?;
                } else {
                    self.set_struct_field(&name, field, value)?;
                }
            }
            [Segment::Index(i)] => {
                self.set_array_element(&name, *i, value)?;
            }
            [Segment::Index(i), Segment::Field(field)] => {
                self.set_array_element_field(&name, *i, field, value)?;
            }
            _ => return Err(too_deep(path)),
        }
        Ok(self)
    }

    /// Looks up a local variable of a function and returns an editor for it.
    ///
    /// Only the initial value of the variable can be rewritten, and only in
    /// builds where the compiler stores it with a constant (`opt-level = 0`).
    pub fn local(&mut self, function: &str, name: &str) -> Result<LocalEditor<'_>> {
        let (func, locals) = self.find_local(function, name)?;
        Ok(LocalEditor::new(self, func, locals))
    }

    fn find_local(
        &self,
        function: &str,
        name: &str,
    ) -> Result<(DwFunction, Vec<crate::dwarf::DwLocal>)> {
        let debug = self.debug()?;
        let suffix = format!("::{function}");
        let having_local = |f: &&DwFunction| f.locals.iter().any(|l| l.name == name);

        let exact: Vec<&DwFunction> = debug
            .functions
            .iter()
            .filter(|f| f.name == function)
            .filter(having_local)
            .collect();
        let candidates = if exact.is_empty() {
            debug
                .functions
                .iter()
                .filter(|f| f.name.ends_with(&suffix))
                .filter(having_local)
                .collect()
        } else {
            exact
        };

        let func = single("function with that local", function, candidates, |f| {
            f.name.clone()
        })?
        .ok_or_else(|| Error::not_found("local variable", format!("{function}::{name}")))?;
        let locals = func
            .locals
            .iter()
            .filter(|l| l.name == name)
            .cloned()
            .collect();
        Ok((func.clone(), locals))
    }

    // ------------------------------------------------------------------
    // File d'attente et validation
    // ------------------------------------------------------------------

    /// Queues an edit, recording the bytes it replaces.
    pub(crate) fn push_patch(
        &mut self,
        file_offset: u64,
        address: Option<u64>,
        new: Vec<u8>,
        description: String,
    ) -> Result<()> {
        self.check_guards(file_offset, new.len() as u64)?;
        let old = self.slice(file_offset, new.len() as u64)?.to_vec();
        self.pending.push(Patch {
            file_offset,
            address,
            old,
            new,
            description,
        })
    }

    /// Protection rules declared by the program (with `ruwrite::protect` /
    /// `ruwrite::protect_all!`).
    ///
    /// A rule with `matches == 0` protects nothing in this build.
    pub fn protections(&self) -> &[Protection] {
        &self.protections
    }

    /// `true` when the program declares at least one protection rule.
    pub fn is_protected(&self) -> bool {
        !self.guards.is_empty()
    }

    /// `true` when `[start, start+len)` falls inside a part hidden with
    /// `#[protect(hide)]`; used to leave it out of [`functions`](Self::functions)
    /// and [`variables`](Self::variables).
    fn is_hidden(&self, start: u64, len: u64) -> bool {
        let end = start.saturating_add(len.max(1));
        self.guards
            .iter()
            .any(|g| g.mode == ProtectionMode::Hidden && start < g.end && g.start < end)
    }

    /// Snapshot of the current bytes of every `#[protect(protected)]` part,
    /// to compare against later with [`verify_integrity`](Self::verify_integrity).
    ///
    /// Take one right after building the release you intend to ship (before
    /// it is signed or distributed) and keep it somewhere safe; it is plain
    /// data, serialisable with any format you like if you add `serde` to it
    /// yourself. The hash is not cryptographic — it only needs to catch
    /// accidental or casual changes, not a determined attacker who also
    /// controls the snapshot.
    pub fn integrity_snapshot(&self) -> IntegritySnapshot {
        let mut entries: Vec<(String, u64)> = self
            .guards
            .iter()
            .filter(|g| g.mode == ProtectionMode::Protected)
            .filter_map(|g| {
                let bytes = self
                    .slice(g.start, g.end.saturating_sub(g.start).min(1 << 24))
                    .ok()?;
                Some((
                    format!("{}@{:#x}", g.what, g.start),
                    protect::fnv1a64_bytes(bytes),
                ))
            })
            .collect();
        entries.sort();
        IntegritySnapshot { entries }
    }

    /// Compares the current bytes of every `#[protect(protected)]` part
    /// against a snapshot taken earlier with [`integrity_snapshot`](Self::integrity_snapshot).
    ///
    /// An empty result means nothing protected has changed. This only
    /// catches a change to a *protected* part; parts declared `immutable` or
    /// left unprotected are not covered (use `protected` for anything you
    /// want checked this way).
    pub fn verify_integrity(&self, snapshot: &IntegritySnapshot) -> Vec<IntegrityViolation> {
        let current = self.integrity_snapshot();
        let mut violations = Vec::new();
        for (what, old_hash) in &snapshot.entries {
            match current.entries.iter().find(|(w, _)| w == what) {
                None => violations.push(IntegrityViolation {
                    what: what.clone(),
                    kind: IntegrityIssue::Missing,
                }),
                Some((_, new_hash)) if new_hash != old_hash => {
                    violations.push(IntegrityViolation {
                        what: what.clone(),
                        kind: IntegrityIssue::Changed,
                    })
                }
                Some(_) => {}
            }
        }
        for (what, _) in &current.entries {
            if !snapshot.entries.iter().any(|(w, _)| w == what) {
                violations.push(IntegrityViolation {
                    what: what.clone(),
                    kind: IntegrityIssue::New,
                });
            }
        }
        violations
    }

    /// Refuses a byte range that overlaps something the program protects.
    ///
    /// When the program protects anything, bytes outside every section (file
    /// headers, section table) are refused too: they could be used to remove
    /// the protection records.
    pub(crate) fn check_guards(&self, offset: u64, len: u64) -> Result<()> {
        if self.guards.is_empty() {
            return Ok(());
        }
        let end = offset.saturating_add(len);
        if let Some(guard) = self.guards.iter().find(|g| offset < g.end && g.start < end) {
            return Err(Error::Protected {
                what: guard.what.clone(),
                rule: guard.rule.clone(),
            });
        }
        let in_section = self.sections.iter().any(|s| {
            s.file_offset
                .is_some_and(|start| offset >= start && end <= start + s.size)
        });
        if !in_section {
            return Err(Error::Protected {
                what: format!("file structure at offset {offset:#x}"),
                rule:
                    "the program declares protected parts, so the file structure is protected too"
                        .into(),
            });
        }
        Ok(())
    }

    /// Edits waiting for a `commit`.
    pub fn pending(&self) -> &[Patch] {
        self.pending.as_slice()
    }

    /// Drops every queued edit.
    pub fn discard(&mut self) {
        self.pending.clear();
    }

    /// Directory holding the program's source code.
    ///
    /// Used to find out whether a local variable is declared `mut` (see
    /// [`LocalEditor::mutability`](crate::LocalEditor::mutability)). The
    /// compiler's recorded path is tried first, then the end of that path
    /// joined to this directory.
    pub fn set_source_root(&mut self, root: impl Into<PathBuf>) -> &mut Self {
        self.source_root = Some(root.into());
        self
    }

    pub(crate) fn source_root(&self) -> Option<&Path> {
        self.source_root.as_deref()
    }

    pub(crate) fn is_forced_mut(&self, function: &str, variable: &str) -> bool {
        self.forced_mut
            .contains(&(function.to_string(), variable.to_string()))
    }

    pub(crate) fn force_mut(&mut self, function: &str, variable: &str) {
        self.forced_mut
            .insert((function.to_string(), variable.to_string()));
    }

    pub(crate) fn code_bytes(&self, address: u64, len: usize) -> Result<&[u8]> {
        self.read_bytes(address, len)
    }

    /// Enables or disables the `<file>.orig` backup made by [`commit`](Self::commit)
    /// (enabled by default; an existing backup is never overwritten).
    pub fn set_backup(&mut self, enabled: bool) -> &mut Self {
        self.backup = enabled;
        self
    }

    // ------------------------------------------------------------------
    // peek / poke — direct, typed access by address, no name needed
    // ------------------------------------------------------------------
    //
    // These work on any build, with or without DWARF: pair them with
    // `find_value` to locate an address first. `set_static` stays the way to
    // go when the variable has a name and the executable has debug info.
    peek_poke!(peek_bool, poke_bool, bool, Value::Bool, Bool);
    peek_poke!(peek_i8, poke_i8, i8, Value::I8, I8);
    peek_poke!(peek_i16, poke_i16, i16, Value::I16, I16);
    peek_poke!(peek_i32, poke_i32, i32, Value::I32, I32);
    peek_poke!(peek_i64, poke_i64, i64, Value::I64, I64);
    peek_poke!(peek_u8, poke_u8, u8, Value::U8, U8);
    peek_poke!(peek_u16, poke_u16, u16, Value::U16, U16);
    peek_poke!(peek_u32, poke_u32, u32, Value::U32, U32);
    peek_poke!(peek_u64, poke_u64, u64, Value::U64, U64);
    peek_poke!(peek_f32, poke_f32, f32, Value::F32, F32);
    peek_poke!(peek_f64, poke_f64, f64, Value::F64, F64);
    peek_poke!(peek_char, poke_char, char, Value::Char, Char);

    // ------------------------------------------------------------------
    // Validation
    // ------------------------------------------------------------------

    /// Applies every queued edit to the executable file.
    ///
    /// All edits are checked first, against the file as it is on disk right
    /// now (a file modified since `open` is refused with
    /// [`Error::BytesMismatch`]); if one fails, nothing is written. The
    /// file is replaced atomically (temporary file + rename), so a process
    /// already running the old binary keeps working.
    pub fn commit(&mut self) -> Result<CommitReport> {
        let target = self.path.clone();
        self.commit_file(&target, true)
    }

    /// Like [`commit`](Self::commit) but writes the patched executable to
    /// `path`, leaving the original file untouched. The `Executable` is then
    /// bound to the new file.
    pub fn commit_to(&mut self, path: impl AsRef<Path>) -> Result<CommitReport> {
        let path = path.as_ref().to_path_buf();
        let report = self.commit_file(&path, false)?;
        if !report.path.is_none() {
            self.path = path;
        }
        Ok(report)
    }

    /// `from_disk` : repartir du contenu actuel du fichier plutôt que de
    /// l'image chargée à l'ouverture, pour refuser le commit si quelqu'un
    /// d'autre a modifié l'exécutable entre-temps.
    fn commit_file(&mut self, target: &Path, from_disk: bool) -> Result<CommitReport> {
        if self.pending.is_empty() {
            return Ok(CommitReport::default());
        }
        let mut image = if from_disk {
            fs::read(target).map_err(|e| Error::io(target, e))?
        } else {
            self.image.clone()
        };
        for patch in self.pending.as_slice() {
            self.check_guards(patch.file_offset, patch.new.len() as u64)?;
        }
        let patches = self.pending.as_slice().len();
        let bytes = self.pending.apply(&mut image)?;

        let target = resolve_symlink(target);
        let backup = if self.backup {
            make_backup(&target)?
        } else {
            None
        };
        write_atomic(&target, &image, &self.path)?;

        self.image = image;
        self.pending.clear();
        Ok(CommitReport {
            patches,
            bytes,
            path: Some(target),
            backup,
            pid: None,
        })
    }

    /// Applies every queued edit to the memory of a running process.
    ///
    /// The process must be running this executable and be owned by the same
    /// user (ptrace permissions apply). Edits stay queued, so a following
    /// [`commit`](Self::commit) makes them permanent. Calling it twice is
    /// harmless. Linux only.
    ///
    /// Memory is rewritten while the program keeps running: patch code that
    /// is not executing at that very moment (functions that are called, not
    /// the one currently on the stack).
    pub fn commit_hot(&mut self, pid: u32) -> Result<CommitReport> {
        for patch in self.pending.as_slice() {
            self.check_guards(patch.file_offset, patch.new.len() as u64)?;
        }
        let written = live::apply(&self.image, pid, self.pending.as_slice())?;
        let bytes = self
            .pending
            .as_slice()
            .iter()
            .map(Patch::len)
            .sum::<usize>();
        Ok(CommitReport {
            patches: written,
            bytes,
            path: None,
            backup: None,
            pid: Some(pid),
        })
    }

    /// `commit_hot`, aimed at the calling process's own `pid` — a program
    /// modifying its own memory, right now, while it keeps running. Meant
    /// for an [`Executable`] opened with [`open_self`](Self::open_self),
    /// though nothing stops calling it on one opened some other way, as
    /// long as it really is the same executable this process is running.
    ///
    /// Everything [`commit_hot`](Self::commit_hot) says still applies: a
    /// function can be patched while running, just not the one currently
    /// executing on the calling thread's own stack at the moment of the
    /// call (its bytes would be rewritten out from under the instructions
    /// the CPU is mid-way through fetching). Patch a *different* function —
    /// one that hasn't been called yet, or is only called later — and the
    /// next call to it runs the new behaviour. Linux only.
    pub fn commit_self(&mut self) -> Result<CommitReport> {
        self.commit_hot(std::process::id())
    }
}

/// Renvoie l'unique élément, `None` s'il n'y en a aucun, ou une erreur
/// `Ambiguous` listant les candidats (dédoublonnés).
/// `get_path`/`set_path` only ever resolve one field or one array index
/// past the `static`'s own name; anything deeper names something neither
/// supports (rather than being silently truncated to what they do).
fn too_deep(path: &str) -> Error {
    Error::Parse(format!(
        "path `{path}` is more deeply nested than `get_path`/`set_path` support \
         (one field or one array index past the static's own name — \
         `NAME`, `NAME.field`, `NAME[i]` or `NAME[i].field`)"
    ))
}

fn single<'a, T>(
    kind: &'static str,
    query: &str,
    mut found: Vec<&'a T>,
    name: impl Fn(&T) -> String,
) -> Result<Option<&'a T>> {
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.pop()),
        _ => {
            let mut candidates: Vec<String> = found.iter().map(|item| name(item)).collect();
            candidates.sort();
            candidates.dedup();
            Err(Error::Ambiguous {
                kind,
                name: query.to_string(),
                candidates,
            })
        }
    }
}

fn resolve_symlink(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Copie `<fichier>` vers `<fichier>.orig` si ce dernier n'existe pas encore.
fn make_backup(target: &Path) -> Result<Option<PathBuf>> {
    if !target.exists() {
        return Ok(None);
    }
    let mut name = target.as_os_str().to_owned();
    name.push(".orig");
    let backup = PathBuf::from(name);
    if backup.exists() {
        return Ok(None);
    }
    fs::copy(target, &backup).map_err(|e| Error::io(&backup, e))?;
    Ok(Some(backup))
}

/// Écrit dans un fichier temporaire voisin puis renomme : le remplacement est
/// atomique et un processus qui exécute l'ancien binaire n'est pas perturbé.
fn write_atomic(target: &Path, image: &[u8], permissions_from: &Path) -> Result<()> {
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "executable".into());
    let tmp = dir.join(format!(".{file_name}.ruwrite-{}.tmp", std::process::id()));

    let write = || -> std::io::Result<()> {
        fs::write(&tmp, image)?;
        // On garde les droits (bit exécutable compris) du fichier d'origine.
        let source = if target.exists() {
            target
        } else {
            permissions_from
        };
        if let Ok(meta) = fs::metadata(source) {
            fs::set_permissions(&tmp, meta.permissions())?;
        }
        fs::File::open(&tmp)?.sync_all()?;
        fs::rename(&tmp, target)
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&tmp);
        Error::io(target, e)
    })
}

fn parse(image: &[u8]) -> Result<Parsed> {
    let file = object::File::parse(image).map_err(|e| Error::Parse(e.to_string()))?;
    let arch = Arch::from(file.architecture());

    let sections: Vec<Section> = file
        .sections()
        .map(|s| Section {
            name: s.name().unwrap_or("").to_string(),
            address: s.address(),
            size: s.size(),
            file_offset: s.file_range().map(|(offset, _)| offset),
            executable: s.kind() == object::SectionKind::Text,
            writable: matches!(
                s.kind(),
                object::SectionKind::Data
                    | object::SectionKind::UninitializedData
                    | object::SectionKind::Tls
                    | object::SectionKind::UninitializedTls
            ),
        })
        .collect();

    let mut functions = Vec::new();
    let mut data_symbols = Vec::new();
    let mut rust_symbols = false;
    for symbol in file.symbols().chain(file.dynamic_symbols()) {
        let Ok(mangled) = symbol.name() else { continue };
        let (name, is_rust_symbol) = crate::demangle::demangle_any(mangled);
        if is_rust_symbol {
            rust_symbols = true;
        }
        if symbol.kind() == SymbolKind::Data && symbol.size() > 0 && symbol.address() != 0 {
            data_symbols.push((name, symbol.address(), symbol.size()));
            continue;
        }
        if symbol.kind() != SymbolKind::Text || symbol.size() == 0 || symbol.address() == 0 {
            continue;
        }
        // Sur ARM 32 bits, le bit de poids faible signale le mode Thumb.
        let address = if arch == Arch::Arm {
            symbol.address() & !1
        } else {
            symbol.address()
        };
        functions.push(Function {
            name,
            mangled: mangled.to_string(),
            address,
            size: symbol.size(),
            file_offset: None,
        });
    }
    functions.sort_by(|a, b| (a.address, &a.mangled).cmp(&(b.address, &b.mangled)));
    functions.dedup_by(|a, b| a.address == b.address && a.mangled == b.mangled);

    let mut relative_relocs = relative_relocations(&file, &arch);

    let info = Info {
        format: file.format().into(),
        arch,
        bits: if file.is_64() { 64 } else { 32 },
        endian: match file.endianness() {
            object::Endianness::Little => Endian::Little,
            object::Endianness::Big => Endian::Big,
        },
        entry: file.entry(),
        is_rust: rust_symbols || has_rust_markers(image),
        has_debug_info: file.has_debug_symbols(),
    };

    let (rules, rules_section) = protect::read_rules(&file);
    relative_relocs.sort_unstable_by_key(|&(place, _)| place);
    let mut parsed = Parsed {
        info,
        sections,
        functions,
        data_symbols,
        rules,
        rules_section,
        relative_relocs,
    };
    // Les décalages dans le fichier se déduisent des sections.
    let offsets: Vec<Option<u64>> = parsed
        .functions
        .iter()
        .map(|f| section_offset(&parsed.sections, f.address))
        .collect();
    for (function, offset) in parsed.functions.iter_mut().zip(offsets) {
        function.file_offset = offset;
    }
    Ok(parsed)
}

fn section_offset(sections: &[Section], address: u64) -> Option<u64> {
    sections.iter().find_map(|s| {
        let base = s.file_offset?;
        (s.address != 0 && (s.address..s.address + s.size).contains(&address))
            .then(|| base + (address - s.address))
    })
}

/// A plain signed integer type of the given width, for encoding an enum's
/// discriminant through the ordinary `Value::encode` machinery instead of
/// duplicating its range checks.
fn signed_of(size: usize) -> ScalarType {
    ScalarType {
        name: format!("i{}", size * 8),
        class: Class::Signed,
        size,
        variants: Vec::new(),
        element: None,
        fields: Vec::new(),
        data_enum: None,
        vec: None,
    }
}

/// The byte range of the file/memory a bitfield's bits fall in: the first
/// byte that holds any of them, through the last.
struct ByteSpan {
    byte_offset: usize,
    len: usize,
}

fn bitfield_span(bits: crate::value::BitField) -> ByteSpan {
    let first_bit = bits.bit_offset as usize;
    let last_bit = first_bit + bits.bit_size as usize - 1;
    let byte_offset = first_bit / 8;
    ByteSpan {
        byte_offset,
        len: last_bit / 8 - byte_offset + 1,
    }
}

/// Reads `bit_size` bits starting at `local_bit_offset` (measured from the
/// start of `bytes`, bit 0 = least-significant bit of `bytes[0]`) as an
/// unsigned value.
fn extract_bits(bytes: &[u8], local_bit_offset: u32, bit_size: u32) -> u128 {
    let mut value: u128 = 0;
    for i in 0..bit_size {
        let total = local_bit_offset + i;
        let byte = bytes[(total / 8) as usize];
        let bit = (byte >> (total % 8)) & 1;
        value |= u128::from(bit) << i;
    }
    value
}

/// The inverse of `extract_bits`: clears then sets `bit_size` bits starting
/// at `local_bit_offset` within `bytes`, leaving every other bit untouched.
fn write_bits(bytes: &mut [u8], local_bit_offset: u32, bit_size: u32, value: u128) {
    for i in 0..bit_size {
        let total = local_bit_offset + i;
        let (byte_idx, bit_idx) = ((total / 8) as usize, total % 8);
        let bit = ((value >> i) & 1) as u8;
        bytes[byte_idx] = (bytes[byte_idx] & !(1 << bit_idx)) | (bit << bit_idx);
    }
}

/// Sign-extends an unsigned `bit_size`-wide value read out of a signed
/// bitfield to a full `i128`.
fn sign_extend(raw: u128, bit_size: u32) -> i128 {
    let shift = 128 - bit_size;
    ((raw as i128) << shift) >> shift
}

/// The inclusive range of values that fit in a `bit_size`-wide bitfield.
fn bit_range(bit_size: u32, signed: bool) -> (i128, i128) {
    if signed {
        (-(1i128 << (bit_size - 1)), (1i128 << (bit_size - 1)) - 1)
    } else {
        (0, (1i128 << bit_size) - 1)
    }
}

/// `(place, target)` for every dynamic `R_*_RELATIVE`-family relocation:
/// a pointer stored as `0` at `place`, meant to be filled in at load time
/// with `target` (plus the load bias, which a file on disk doesn't have).
/// Only the handful of architectures ruwrite otherwise supports are
/// recognised; anywhere else, a zeroed pointer field simply stays
/// unresolvable (see [`Executable::resolve_pointer`]).
///
/// ELF-only: a PE or Mach-O static's pointer is already the real address in
/// the file (no separate relocation table needed to get it), as confirmed
/// against both formats' synthetic test images.
fn relative_relocations(file: &object::File, arch: &Arch) -> Vec<(u64, u64)> {
    let Some(relocs) = file.dynamic_relocations() else {
        return Vec::new();
    };
    relocs
        .filter_map(|(place, reloc)| {
            let object::RelocationFlags::Elf { r_type } = reloc.flags() else {
                return None;
            };
            let expected = match arch {
                Arch::X86_64 => Some(8),                  // R_X86_64_RELATIVE
                Arch::X86 => Some(8),                     // R_386_RELATIVE
                Arch::Aarch64 => Some(1027),              // R_AARCH64_RELATIVE
                Arch::Arm => Some(23),                    // R_ARM_RELATIVE
                Arch::Riscv64 | Arch::Riscv32 => Some(3), // R_RISCV_RELATIVE
                _ => None,
            };
            let is_relative = matches!(expected, Some(n) if r_type.0 == n);
            is_relative.then_some((place, reloc.addend() as u64))
        })
        .collect()
}

/// Marques laissées par `rustc` même dans un binaire sans symboles.
fn has_rust_markers(image: &[u8]) -> bool {
    const MARKERS: [&[u8]; 3] = [b"/rustc/", b"rust_begin_unwind", b"RUST_BACKTRACE"];
    MARKERS
        .iter()
        .any(|m| memchr::memmem::find(image, m).is_some())
}

/// Transforme les règles déclarées par le programme en plages d'octets.
fn build_guards(parsed: &Parsed) -> (Vec<Protection>, Vec<Guard>) {
    let mut protections = Vec::new();
    let mut guards = Vec::new();
    if parsed.rules.is_empty() {
        return (protections, guards);
    }

    // La section qui porte les règles est elle-même protégée.
    if let Some((start, end)) = parsed.rules_section {
        guards.push(Guard {
            start,
            end,
            what: "the protection records".into(),
            rule: "they define what is protected".into(),
            mode: ProtectionMode::Immutable,
        });
    }

    // Sans table de symboles (exécutable strippé), les noms déclarés ne
    // peuvent pas être retrouvés : on verrouille tout plutôt que de laisser
    // croire que la protection s'applique.
    let unresolvable = parsed.functions.is_empty() && parsed.data_symbols.is_empty();
    let locks_something = parsed
        .rules
        .iter()
        .any(|r| r.mode != ProtectionMode::Editable);
    if unresolvable && locks_something {
        guards.push(Guard {
            start: 0,
            end: u64::MAX,
            what: "the executable".into(),
            rule: "it declares protected parts but has no symbol table (stripped), \
                   so they cannot be located: everything is protected"
                .into(),
            mode: ProtectionMode::Immutable,
        });
    }

    for rule in &parsed.rules {
        let locks = rule.mode != ProtectionMode::Editable;
        let mode = rule.mode;
        let mut matches = 0;
        let mut record = |target, start: u64, end: u64, what: String| {
            matches += 1;
            if locks {
                guards.push(Guard {
                    start,
                    end,
                    what,
                    rule: format!("{target} ({mode})"),
                    mode,
                });
            }
        };

        let target = match &rule.target {
            RawTarget::Everything => {
                record(
                    ProtectionTarget::Everything.to_string(),
                    0,
                    u64::MAX,
                    "the executable".into(),
                );
                ProtectionTarget::Everything
            }
            RawTarget::Function(pattern) => {
                for f in &parsed.functions {
                    if let (true, Some(start)) =
                        (protect::name_matches(&f.name, pattern), f.file_offset)
                    {
                        record(
                            ProtectionTarget::Function(pattern.clone()).to_string(),
                            start,
                            start + f.size,
                            format!("function `{}`", f.name),
                        );
                    }
                }
                ProtectionTarget::Function(pattern.clone())
            }
            RawTarget::Static(pattern) => {
                for (name, address, size) in &parsed.data_symbols {
                    if !protect::name_matches(name, pattern) {
                        continue;
                    }
                    if let Some(start) = section_offset(&parsed.sections, *address) {
                        record(
                            ProtectionTarget::Static(pattern.clone()).to_string(),
                            start,
                            start + size,
                            format!("static `{name}`"),
                        );
                    }
                }
                ProtectionTarget::Static(pattern.clone())
            }
            RawTarget::HiddenName(hash) => {
                for f in &parsed.functions {
                    if protect::fnv1a64(protect::last_segment(&f.name)) == *hash {
                        if let Some(start) = f.file_offset {
                            record(
                                "a hidden function".into(),
                                start,
                                start + f.size,
                                "a hidden function".into(),
                            );
                        }
                    }
                }
                for (name, address, size) in &parsed.data_symbols {
                    if protect::fnv1a64(protect::last_segment(name)) == *hash {
                        if let Some(start) = section_offset(&parsed.sections, *address) {
                            record(
                                "a hidden static".into(),
                                start,
                                start + size,
                                "a hidden static".into(),
                            );
                        }
                    }
                }
                ProtectionTarget::HiddenName(*hash)
            }
        };
        protections.push(Protection {
            target,
            mode: rule.mode,
            matches,
        });
    }
    (protections, guards)
}

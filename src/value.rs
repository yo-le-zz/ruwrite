//! Scalar values that can be read from or written to a variable.

use std::fmt;

use crate::arch::Endian;
use crate::error::{Error, Result};

/// Broad category of a scalar type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// `bool`.
    Bool,
    /// Signed integers (`i8` .. `i64`, `isize`, `i128`).
    Signed,
    /// Unsigned integers (`u8` .. `u64`, `usize`, `u128`).
    Unsigned,
    /// `f32` and `f64`.
    Float,
    /// `char` — a 4-byte Unicode scalar value (`DW_ATE_UTF`). Kept separate
    /// from `Unsigned`, which the same 4 bytes would otherwise also match,
    /// so that an edit is checked against `char::from_u32` (surrogates and
    /// anything past `U+10FFFF` are not valid, and `std::mem::transmute`-ing
    /// one into a `char` is instant undefined behaviour) rather than just
    /// against "fits in 4 bytes".
    Char,
    /// Anything else (structs, arrays, pointers...): only raw bytes can be written.
    Other,
}

impl Class {
    fn expected(self) -> &'static str {
        match self {
            Class::Bool => "a bool",
            Class::Signed | Class::Unsigned => "an integer",
            Class::Float => "a float",
            Class::Char => "a char",
            Class::Other => "raw bytes",
        }
    }
}

/// Description of the storage of a scalar: its category and its size in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScalarType {
    /// Name as written in the source (`i32`, `bool`, ...).
    pub name: String,
    /// Category of the type.
    pub class: Class,
    /// Size in bytes.
    pub size: usize,
    /// For a fieldless (C-like) enum — Rust's `enum Color { Red, Green }` or
    /// a C/C++ `enum`/`enum class` — every named value it can hold. Empty
    /// for anything else. Read and written through `Executable::enum_static`
    /// and `Executable::set_enum`.
    pub variants: Vec<EnumVariant>,
    /// For a fixed-size array (`[T; N]`), the element's own type — `None`
    /// for anything else. Its count isn't stored separately: it's always
    /// `size / element.size`. Read and written element-by-element through
    /// `Executable::array_static` and `Executable::set_array_element`.
    pub element: Option<Box<ScalarType>>,
    /// For a struct, class or union, every named field it has, in
    /// declaration order. Empty for anything else. Read and written
    /// field-by-field through `Executable::struct_static` and
    /// `Executable::set_struct_field`.
    pub fields: Vec<StructField>,
    /// `Some` when this is a Rust enum that carries data in at least one
    /// variant (`enum Msg { Quit, Move { x: i32, y: i32 }, Write(i32) }`),
    /// as opposed to a fieldless one (`variants` above). `fields` is always
    /// empty in that case — a data-carrying enum's layout varies by
    /// variant, so it has no fixed field list of its own. Read and written
    /// through `Executable::enum_variant_name`, `Executable::enum_data_static`
    /// and `Executable::set_enum_variant_field`.
    pub data_enum: Option<Box<DataEnum>>,
    /// `Some` when this is a Rust `Vec<T>` whose internal layout (`buf` /
    /// `len`, themselves nested through `RawVec`/`RawVecInner`/`Unique`/
    /// `NonNull`) was recognised well enough to locate its length and its
    /// heap-data pointer, and whose element `T` is itself a scalar. `None`
    /// either for anything that isn't a `Vec`, or for a `Vec` whose layout
    /// (not a stable ABI — this is read from real field names and nesting,
    /// not assumed) didn't match what was recognised, or whose element
    /// isn't a scalar. Read through `Executable::vec_static` and
    /// `Executable::vec_static_live`.
    pub vec: Option<Box<VecLayout>>,
}

/// Where inside a Rust `Vec<T>` its length and heap-data pointer actually
/// live, as found by walking its real (not stable, but read from DWARF
/// rather than assumed) internal field nesting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VecLayout {
    /// Byte offset of the `usize` length field from the start of the `Vec`.
    pub len_offset: usize,
    /// Byte offset of the heap-data pointer field from the start of the
    /// `Vec` (a plain `usize`-sized address once read, not followed yet).
    pub ptr_offset: usize,
    /// Byte width of both `len_offset` and `ptr_offset`'s fields — `usize`
    /// and a pointer are always the same width on a given target (4 bytes
    /// on 32-bit, 8 on 64-bit).
    pub width: usize,
    /// The element type `T`'s own `ScalarType` (`Vec<T>`'s template
    /// parameter), used to decode each element once the pointer is
    /// followed.
    pub element: Box<ScalarType>,
}

/// A Rust enum that carries data, as found in DWARF (`DW_TAG_variant_part`
/// inside the enum's own `DW_TAG_structure_type`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataEnum {
    /// The hidden discriminant field's own type (used only to tell its
    /// signedness) and byte offset within the enum.
    pub discriminant: Box<ScalarType>,
    /// Byte offset of the discriminant from the start of the enum.
    pub discriminant_offset: usize,
    /// Every variant, in declaration order.
    pub variants: Vec<DataVariant>,
}

/// One variant of a data-carrying enum (`DW_TAG_variant`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataVariant {
    /// The variant's own name.
    pub name: String,
    /// Its discriminant value, matching `DataEnum::discriminant`'s width
    /// and signedness.
    pub discr_value: i128,
    /// The variant's own payload fields, same shape as a plain struct's —
    /// a tuple variant's fields are named `__0`, `__1`, ... (rustc's own
    /// naming), a fieldless variant simply has none. Offsets are already
    /// relative to the enum's own start, not this payload's.
    pub fields: Vec<StructField>,
}

/// One named field of a struct, class or union, as found in DWARF
/// (`DW_TAG_member`): its name, byte offset from the start of the
/// containing value, and its own type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructField {
    /// The field's own name.
    pub name: String,
    /// Offset in bytes from the start of the struct (`DW_AT_data_member_location`).
    /// For a bitfield (`bits` is `Some`), this is just `bits.bit_offset / 8`
    /// rounded down — the byte containing its first bit, not necessarily
    /// where a whole `Self::ty`-sized value starts.
    pub offset: usize,
    /// The field's own type. For a bitfield this is the declared type of
    /// the underlying storage (`unsigned int`, say) — its `size` spans more
    /// than just this field, so it's only used to tell signed from unsigned.
    pub ty: Box<ScalarType>,
    /// `Some` when this is a bitfield (`int x : 3;`): its position and
    /// width, straight from DWARF5's `DW_AT_data_bit_offset`/`DW_AT_bit_size`
    /// (bit 0 is the least-significant bit of the struct's first byte, bit 8
    /// the least-significant bit of its second, and so on — a purely
    /// positional convention, the same on big- and little-endian targets).
    /// `None` for an ordinary, byte-aligned field. A bitfield is skipped by
    /// `struct_static`/`set_struct_field` (its bits don't line up with a
    /// whole `Value`) and read or written instead through
    /// `Executable::struct_bitfield`/`set_struct_bitfield`.
    pub bits: Option<BitField>,
}

/// A bitfield member's position, in bits, as DWARF5 gives it directly
/// (`DW_AT_data_bit_offset`, `DW_AT_bit_size`) — no reconstruction from the
/// older, storage-unit-relative `DW_AT_bit_offset` attribute, which is
/// ambiguous without knowing the target's bit-numbering convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitField {
    /// Offset in bits from the start of the containing struct.
    pub bit_offset: u32,
    /// Width in bits.
    pub bit_size: u32,
}

/// One named value of a fieldless enum, as found in DWARF
/// (`DW_TAG_enumerator`): `Color::Green = 1` becomes `{ name: "Green", value: 1 }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumVariant {
    /// The variant's own name (never namespace-qualified).
    pub name: String,
    /// Its discriminant, widened to `i128` so it fits whatever the
    /// underlying type's width and signedness are.
    pub value: i128,
}

/// A scalar value (`bool`, integers, floats).
///
/// Every primitive converts into a `Value` with `From`, so APIs taking
/// `impl Into<Value>` accept plain literals: `exe.set_static("LIMIT", 5)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    /// `bool`.
    Bool(bool),
    /// `i8`.
    I8(i8),
    /// `i16`.
    I16(i16),
    /// `i32`.
    I32(i32),
    /// `i64`.
    I64(i64),
    /// `u8`.
    U8(u8),
    /// `u16`.
    U16(u16),
    /// `u32`.
    U32(u32),
    /// `u64`.
    U64(u64),
    /// `f32`.
    F32(f32),
    /// `f64`.
    F64(f64),
    /// `char` — always a valid Unicode scalar value, by construction.
    Char(char),
}

macro_rules! impl_from {
    ($($ty:ty => $variant:ident),* $(,)?) => {
        $(impl From<$ty> for Value {
            fn from(v: $ty) -> Self { Value::$variant(v) }
        })*
    };
}

impl_from!(
    bool => Bool, i8 => I8, i16 => I16, i32 => I32, i64 => I64,
    u8 => U8, u16 => U16, u32 => U32, u64 => U64, f32 => F32, f64 => F64,
    char => Char,
);

macro_rules! impl_named_constructor {
    ($($name:ident: $ty:ty => $variant:ident),* $(,)?) => {
        $(
            #[doc = concat!(
                "Builds a `", stringify!($ty), "` value: the number stays separate \\
                 from its type, instead of a literal suffix like `3", stringify!($ty), "`."
            )]
            pub fn $name(n: $ty) -> Value {
                Value::$variant(n)
            }
        )*
    };
}

impl Value {
    /// Builds a `bool` value.
    pub fn bool(b: bool) -> Value {
        Value::Bool(b)
    }

    /// Builds a `char` value. Always a valid Unicode scalar value, since
    /// `char` itself guarantees that.
    pub fn char(c: char) -> Value {
        Value::Char(c)
    }

    impl_named_constructor!(
        i8: i8 => I8, i16: i16 => I16, i32: i32 => I32, i64: i64 => I64,
        u8: u8 => U8, u16: u16 => U16, u32: u32 => U32, u64: u64 => U64,
        f32: f32 => F32, f64: f64 => F64,
    );
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Bool(v) => write!(f, "{v}"),
            Value::I8(v) => write!(f, "{v}"),
            Value::I16(v) => write!(f, "{v}"),
            Value::I32(v) => write!(f, "{v}"),
            Value::I64(v) => write!(f, "{v}"),
            Value::U8(v) => write!(f, "{v}"),
            Value::U16(v) => write!(f, "{v}"),
            Value::U32(v) => write!(f, "{v}"),
            Value::U64(v) => write!(f, "{v}"),
            Value::F32(v) => write!(f, "{v}"),
            Value::F64(v) => write!(f, "{v}"),
            Value::Char(v) => write!(f, "{v:?}"),
        }
    }
}

impl Value {
    /// Rust name of the type of this value (`"i32"`, `"u8"`, ...).
    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Bool(_) => "bool",
            Value::I8(_) => "i8",
            Value::I16(_) => "i16",
            Value::I32(_) => "i32",
            Value::I64(_) => "i64",
            Value::U8(_) => "u8",
            Value::U16(_) => "u16",
            Value::U32(_) => "u32",
            Value::U64(_) => "u64",
            Value::F32(_) => "f32",
            Value::F64(_) => "f64",
            Value::Char(_) => "char",
        }
    }

    /// Size in bytes of this value's own type (1 for `bool`/`i8`/`u8`, 8 for
    /// `i64`/`u64`/`f64`, ...).
    pub fn size(&self) -> usize {
        match self {
            Value::Bool(_) | Value::I8(_) | Value::U8(_) => 1,
            Value::I16(_) | Value::U16(_) => 2,
            Value::I32(_) | Value::U32(_) | Value::F32(_) | Value::Char(_) => 4,
            Value::I64(_) | Value::U64(_) | Value::F64(_) => 8,
        }
    }

    /// Category of this value.
    pub fn class(&self) -> Class {
        match self {
            Value::Bool(_) => Class::Bool,
            Value::I8(_) | Value::I16(_) | Value::I32(_) | Value::I64(_) => Class::Signed,
            Value::U8(_) | Value::U16(_) | Value::U32(_) | Value::U64(_) => Class::Unsigned,
            Value::F32(_) | Value::F64(_) => Class::Float,
            Value::Char(_) => Class::Char,
        }
    }

    /// Integer content widened to `i128`, `None` for bools and floats.
    pub fn as_int(&self) -> Option<i128> {
        Some(match *self {
            Value::I8(v) => v.into(),
            Value::I16(v) => v.into(),
            Value::I32(v) => v.into(),
            Value::I64(v) => v.into(),
            Value::U8(v) => v.into(),
            Value::U16(v) => v.into(),
            Value::U32(v) => v.into(),
            Value::U64(v) => v.into(),
            _ => return None,
        })
    }

    /// The type of this value itself (its own name, class and size),
    /// usable as a [`ScalarType`] when no variable description is at hand —
    /// this is what lets a value be recognised in memory without DWARF.
    pub fn own_type(&self) -> ScalarType {
        ScalarType {
            name: self.type_name().into(),
            class: self.class(),
            size: self.size(),
            variants: Vec::new(),
            element: None,
            fields: Vec::new(),
            data_enum: None,
            vec: None,
        }
    }

    /// Encodes this value for a destination of the given type.
    ///
    /// Integers are range-checked against the destination (so `2u8` can be
    /// stored in an `i32` slot, but `300` cannot be stored in a `u8` slot).
    pub fn encode(&self, target: &ScalarType, endian: Endian) -> Result<Vec<u8>> {
        let mismatch = || Error::TypeMismatch {
            target: target.name.clone(),
            expected: target.class.expected(),
            got: self.type_name(),
        };
        let out_of_range = || Error::ValueOutOfRange {
            value: self.to_string(),
            target: format!("{} ({} bytes)", target.name, target.size),
        };

        match target.class {
            Class::Bool => match self {
                Value::Bool(v) => Ok(vec![u8::from(*v)]),
                _ => Err(mismatch()),
            },
            Class::Signed | Class::Unsigned => {
                let v = self.as_int().ok_or_else(mismatch)?;
                if target.size == 0 || target.size > 16 {
                    return Err(out_of_range());
                }
                let bits = target.size * 8;
                let (min, max) = if target.class == Class::Signed {
                    (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
                } else if bits == 128 {
                    (0, i128::MAX)
                } else {
                    (0, (1i128 << bits) - 1)
                };
                if v < min || v > max {
                    return Err(out_of_range());
                }
                let le = v.to_le_bytes();
                let mut bytes = le[..target.size].to_vec();
                if endian == Endian::Big {
                    bytes.reverse();
                }
                Ok(bytes)
            }
            Class::Float => {
                let mut bytes = match (self, target.size) {
                    (Value::F32(v), 4) => v.to_le_bytes().to_vec(),
                    (Value::F64(v), 8) => v.to_le_bytes().to_vec(),
                    (Value::F64(v), 4) => (*v as f32).to_le_bytes().to_vec(),
                    (Value::F32(v), 8) => f64::from(*v).to_le_bytes().to_vec(),
                    (Value::F32(_) | Value::F64(_), _) => return Err(out_of_range()),
                    _ => return Err(mismatch()),
                };
                if endian == Endian::Big {
                    bytes.reverse();
                }
                Ok(bytes)
            }
            Class::Char => match self {
                Value::Char(c) if target.size == 4 => {
                    let mut bytes = (*c as u32).to_le_bytes().to_vec();
                    if endian == Endian::Big {
                        bytes.reverse();
                    }
                    Ok(bytes)
                }
                Value::Char(_) => Err(out_of_range()),
                _ => Err(mismatch()),
            },
            Class::Other => Err(mismatch()),
        }
    }

    /// Decodes bytes read from a variable of the given type.
    pub fn decode(bytes: &[u8], target: &ScalarType, endian: Endian) -> Result<Value> {
        if bytes.len() != target.size {
            return Err(Error::SizeMismatch {
                expected: target.size,
                got: bytes.len(),
            });
        }
        let mut le = bytes.to_vec();
        if endian == Endian::Big {
            le.reverse();
        }
        let unsupported = || Error::TypeMismatch {
            target: target.name.clone(),
            expected: "a scalar of 1, 2, 4 or 8 bytes",
            got: "raw bytes",
        };
        match (target.class, target.size) {
            (Class::Bool, 1) => Ok(Value::Bool(le[0] != 0)),
            (Class::Signed, 1) => Ok(Value::I8(le[0] as i8)),
            (Class::Signed, 2) => Ok(Value::I16(i16::from_le_bytes([le[0], le[1]]))),
            (Class::Signed, 4) => Ok(Value::I32(i32::from_le_bytes(le[..4].try_into().unwrap()))),
            (Class::Signed, 8) => Ok(Value::I64(i64::from_le_bytes(le[..8].try_into().unwrap()))),
            (Class::Unsigned, 1) => Ok(Value::U8(le[0])),
            (Class::Unsigned, 2) => Ok(Value::U16(u16::from_le_bytes([le[0], le[1]]))),
            (Class::Unsigned, 4) => Ok(Value::U32(u32::from_le_bytes(le[..4].try_into().unwrap()))),
            (Class::Unsigned, 8) => Ok(Value::U64(u64::from_le_bytes(le[..8].try_into().unwrap()))),
            (Class::Float, 4) => Ok(Value::F32(f32::from_le_bytes(le[..4].try_into().unwrap()))),
            (Class::Float, 8) => Ok(Value::F64(f64::from_le_bytes(le[..8].try_into().unwrap()))),
            (Class::Char, 4) => {
                let n = u32::from_le_bytes(le[..4].try_into().unwrap());
                char::from_u32(n).map(Value::Char).ok_or_else(|| {
                    Error::Parse(format!(
                        "`{}` holds {n:#x}, not a valid Unicode scalar value",
                        target.name
                    ))
                })
            }
            _ => Err(unsupported()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ty(name: &str, class: Class, size: usize) -> ScalarType {
        ScalarType {
            name: name.into(),
            class,
            size,
            variants: Vec::new(),
            element: None,
            fields: Vec::new(),
            data_enum: None,
            vec: None,
        }
    }

    #[test]
    fn small_unsigned_fits_in_wider_signed_slot() {
        let bytes = Value::from(2u8)
            .encode(&ty("i32", Class::Signed, 4), Endian::Little)
            .unwrap();
        assert_eq!(bytes, [2, 0, 0, 0]);
    }

    #[test]
    fn out_of_range_is_rejected() {
        let err = Value::from(300).encode(&ty("u8", Class::Unsigned, 1), Endian::Little);
        assert!(matches!(err, Err(Error::ValueOutOfRange { .. })));
        let err = Value::from(-1).encode(&ty("u32", Class::Unsigned, 4), Endian::Little);
        assert!(matches!(err, Err(Error::ValueOutOfRange { .. })));
    }

    #[test]
    fn negative_numbers_are_two_complement() {
        let bytes = Value::from(-2i32)
            .encode(&ty("i16", Class::Signed, 2), Endian::Little)
            .unwrap();
        assert_eq!(bytes, [0xfe, 0xff]);
    }

    #[test]
    fn big_endian_reverses_bytes() {
        let bytes = Value::from(0x0102u16)
            .encode(&ty("u16", Class::Unsigned, 2), Endian::Big)
            .unwrap();
        assert_eq!(bytes, [0x01, 0x02]);
    }

    #[test]
    fn kinds_do_not_mix() {
        let err = Value::from(1.5f32).encode(&ty("i32", Class::Signed, 4), Endian::Little);
        assert!(matches!(err, Err(Error::TypeMismatch { .. })));
        let err = Value::from(1).encode(&ty("bool", Class::Bool, 1), Endian::Little);
        assert!(matches!(err, Err(Error::TypeMismatch { .. })));
    }

    #[test]
    fn floats_round_trip() {
        let t = ty("f32", Class::Float, 4);
        let bytes = Value::from(1.5f32).encode(&t, Endian::Little).unwrap();
        assert_eq!(
            Value::decode(&bytes, &t, Endian::Little).unwrap(),
            Value::F32(1.5)
        );
        let t = ty("f64", Class::Float, 8);
        let bytes = Value::from(-0.25f64).encode(&t, Endian::Big).unwrap();
        assert_eq!(
            Value::decode(&bytes, &t, Endian::Big).unwrap(),
            Value::F64(-0.25)
        );
    }

    #[test]
    fn chars_round_trip_through_their_codepoint() {
        let t = ty("char", Class::Char, 4);
        let bytes = Value::char('é').encode(&t, Endian::Little).unwrap();
        assert_eq!(bytes, ('é' as u32).to_le_bytes());
        assert_eq!(
            Value::decode(&bytes, &t, Endian::Little).unwrap(),
            Value::Char('é')
        );
    }

    #[test]
    fn a_surrogate_codepoint_is_not_a_valid_char() {
        // 0xD800 is a UTF-16 surrogate half: not a valid Unicode scalar
        // value, so not a valid Rust `char` — decoding it must fail rather
        // than silently hand back something `unsafe { transmute }` could
        // have produced only through undefined behaviour.
        let t = ty("char", Class::Char, 4);
        let err = Value::decode(&0xD800u32.to_le_bytes(), &t, Endian::Little);
        assert!(matches!(err, Err(Error::Parse(_))));
    }

    #[test]
    fn a_plain_integer_is_not_accepted_where_a_char_is_expected() {
        let t = ty("char", Class::Char, 4);
        let err = Value::from(65u32).encode(&t, Endian::Little);
        assert!(matches!(err, Err(Error::TypeMismatch { .. })));
    }

    #[test]
    fn decode_checks_length() {
        let t = ty("u32", Class::Unsigned, 4);
        assert!(matches!(
            Value::decode(&[1, 2], &t, Endian::Little),
            Err(Error::SizeMismatch { .. })
        ));
    }
}

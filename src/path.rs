//! A tiny path-expression grammar for `Executable::get_path`/`set_path`:
//! `NAME`, `NAME.field`, `NAME[index]`, `NAME[index].field` — just deep
//! enough to name anything the specific, type-shape-aware APIs already
//! read or write (a scalar `static`, one of its fields, one of its array
//! elements, one field of one element of an array of structs), so generic
//! code (a config-driven list of `(path, value)` edits, say) can target
//! any of them without first working out which specific method applies.
//!
//! This is deliberately not a general expression language: no nested field
//! access past the first (`a.b.c`), no chained indices (`a[0][1]`), no
//! wildcards. Each of those would need a *different* type-shape-aware
//! read than the ones already exposed (and, for deep field chasing, would
//! run back into the same combinatorial-blowup risk `dwarf.rs`'s `depth`
//! guard exists to prevent) — so rather than silently stopping short of
//! what the syntax suggests, parsing simply refuses anything deeper.

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Segment {
    Field(String),
    Index(usize),
}

/// Splits `path` into its root name and the (at most two) segments after
/// it. Never silently truncates a longer path — `Executable::get_path`/
/// `set_path` reject anything with more than two segments themselves, but
/// parsing still returns every segment found so that error can name
/// exactly how deep the path actually went.
/// A valid character inside an identifier (a `static`'s own name or a
/// field name) — kept deliberately strict (ASCII letters, digits,
/// underscore) so a typo or a stray character (a C-style `->`, a loose
/// `::`) is caught here with a clear message, rather than silently folded
/// into a name that then simply fails to be found.
fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub(crate) fn parse(path: &str) -> Result<(String, Vec<Segment>)> {
    let bytes = path.as_bytes();
    let mut i = 0;

    let start = i;
    while i < bytes.len() && is_ident_char(bytes[i]) {
        i += 1;
    }
    if i == start {
        return Err(Error::Parse(format!("empty path `{path}`")));
    }
    let name = path[start..i].to_string();

    let mut segments = Vec::new();
    while i < bytes.len() {
        match bytes[i] {
            b'.' => {
                i += 1;
                let start = i;
                while i < bytes.len() && is_ident_char(bytes[i]) {
                    i += 1;
                }
                if i == start {
                    return Err(Error::Parse(format!(
                        "empty field name after `.` in path `{path}`"
                    )));
                }
                segments.push(Segment::Field(path[start..i].to_string()));
            }
            b'[' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b']' {
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err(Error::Parse(format!(
                        "unterminated `[` in path `{path}` (missing `]`)"
                    )));
                }
                let digits = &path[start..i];
                let index: usize = digits.parse().map_err(|_| {
                    Error::Parse(format!(
                        "`{digits}` is not a valid array index in path `{path}`"
                    ))
                })?;
                segments.push(Segment::Index(index));
                i += 1; // le `]`
            }
            other => {
                return Err(Error::Parse(format!(
                    "unexpected `{}` in path `{path}` (expected `.field` or `[index]`)",
                    other as char
                )));
            }
        }
    }
    Ok((name, segments))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_bare_name() {
        assert_eq!(parse("ORIGIN").unwrap(), ("ORIGIN".into(), vec![]));
    }

    #[test]
    fn parses_a_field() {
        assert_eq!(
            parse("ORIGIN.x").unwrap(),
            ("ORIGIN".into(), vec![Segment::Field("x".into())])
        );
    }

    #[test]
    fn parses_an_index() {
        assert_eq!(
            parse("GRID[1]").unwrap(),
            ("GRID".into(), vec![Segment::Index(1)])
        );
    }

    #[test]
    fn parses_an_index_then_a_field() {
        assert_eq!(
            parse("GRID[1].y").unwrap(),
            (
                "GRID".into(),
                vec![Segment::Index(1), Segment::Field("y".into())]
            )
        );
    }

    #[test]
    fn parses_a_field_then_an_index_too() {
        // Pas géré par `get_path`/`set_path` (plus profond que ce qu'elles
        // supportent), mais le parseur lui-même n'a aucune raison de s'y
        // arrêter : c'est `exe.rs` qui refuse, avec un message qui connaît
        // la forme réelle du chemin.
        assert_eq!(
            parse("A.b[2]").unwrap(),
            (
                "A".into(),
                vec![Segment::Field("b".into()), Segment::Index(2)]
            )
        );
    }

    #[test]
    fn rejects_an_empty_path() {
        assert!(parse("").is_err());
    }

    #[test]
    fn rejects_an_empty_field_name() {
        assert!(parse("A.").is_err());
        assert!(parse("A..b").is_err());
    }

    #[test]
    fn rejects_an_unterminated_bracket() {
        assert!(parse("A[1").is_err());
    }

    #[test]
    fn rejects_a_non_numeric_index() {
        assert!(parse("A[x]").is_err());
    }

    #[test]
    fn rejects_a_stray_character() {
        assert!(parse("A->b").is_err());
    }
}

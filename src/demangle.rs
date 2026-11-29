//! A readable name for a mangled symbol, whichever language mangled it.
//!
//! Shared between symbol-table reading ([`crate::exe`]) and debug-info
//! reading ([`crate::dwarf`]), so a function's name agrees between the two:
//! `local()`/`function()` look a `DwFunction` up by the same name
//! [`crate::exe::Executable::functions`] reports for it.

/// A readable name for `mangled`: Rust demangling first, then Itanium C++
/// (covers GCC and Clang on Linux/macOS/MinGW), and the raw symbol —
/// typically already a plain name, for C — when neither applies. The second
/// element is `true` when the symbol demangled as Rust, which is how
/// [`crate::exe::Executable::open`] recognises a Rust binary.
///
/// The C++ case also drops the trailing parameter list (`(int, char*)`):
/// ruwrite's function names are a flat, parenthesis-free path everywhere
/// else (`demo::compute`, not `demo::compute(int)`), which keeps lookup and
/// display consistent — at the cost of not distinguishing overloads by
/// signature, an acceptable limitation for this early C++ support.
pub(crate) fn demangle_any(mangled: &str) -> (String, bool) {
    if let Ok(sym) = rustc_demangle::try_demangle(mangled) {
        return (format!("{sym:#}"), true);
    }
    if let Ok(sym) = cpp_demangle::Symbol::new(mangled) {
        if let Ok(full) = sym.demangle() {
            return (strip_cpp_param_list(&full).to_string(), false);
        }
    }
    (mangled.to_string(), false)
}

/// Drops a trailing, balanced `(...)` parameter list, if any.
fn strip_cpp_param_list(name: &str) -> &str {
    if !name.ends_with(')') {
        return name;
    }
    let bytes = name.as_bytes();
    let mut depth = 0i32;
    for i in (0..bytes.len()).rev() {
        match bytes[i] {
            b')' => depth += 1,
            b'(' => {
                depth -= 1;
                if depth == 0 {
                    return name[..i].trim_end();
                }
            }
            _ => {}
        }
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_c_symbol_passes_through_unchanged() {
        assert_eq!(demangle_any("compute"), ("compute".to_string(), false));
    }

    #[test]
    fn a_rust_symbol_is_demangled_and_flagged() {
        let (name, is_rust) = demangle_any("_ZN4demo7compute17h0123456789abcdefE");
        assert_eq!(name, "demo::compute");
        assert!(is_rust);
    }

    #[test]
    fn a_cpp_symbol_is_demangled_without_the_parameter_list() {
        let (name, is_rust) = demangle_any("_ZN4demo7computeEv");
        assert_eq!(name, "demo::compute");
        assert!(!is_rust);
    }

    #[test]
    fn an_overload_with_arguments_still_loses_its_parameter_list() {
        let (name, _) = demangle_any("_ZN4demo7computeEi");
        assert_eq!(name, "demo::compute");
    }
}

//! Early support for plain C and C++ binaries.
//!
//! ruwrite's symbol and DWARF reading were never actually Rust-specific
//! (the "Rust" check only gates `Executable::open`'s friendlier error
//! message); `open_any` always skipped it. What these tests lock in is the
//! part that genuinely needed fixing to make that useful: naming a function
//! the same way whether it's found via the symbol table or via DWARF (so
//! `local()`/`function()` can find it), and a CFA-relative frame base (GCC
//! and Clang's default `push rbp; mov rbp, rsp` prologue, as opposed to
//! rustc's usual plain-register frame base) resolving to the right address.
//!
//! Each test compiles a tiny program with the host's C or C++ compiler, so
//! it's skipped (with a message on stderr) rather than failing when neither
//! is installed.

use std::path::{Path, PathBuf};
use std::process::Command;

use ruwrite::{Executable, Value};

/// A tiny compiled sample, cleaned up on drop. `None` when the compiler
/// isn't available, in which case the test using it returns early.
struct Compiled(Option<PathBuf>);

impl Drop for Compiled {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn compile(compiler: &str, tag: &str, source: &str) -> Compiled {
    let dir = std::env::temp_dir().join(format!("ruwrite-csupport-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ext = if compiler == "g++" { "cpp" } else { "c" };
    let src_path = dir.join(format!("{tag}.{ext}"));
    let bin_path = dir.join(tag);
    std::fs::write(&src_path, source).unwrap();

    let status = Command::new(compiler)
        .args(["-g", "-O0", "-fno-stack-protector", "-o"])
        .arg(&bin_path)
        .arg(&src_path)
        .status();
    match status {
        Ok(s) if s.success() => Compiled(Some(bin_path)),
        Ok(s) => {
            eprintln!("skipping: {compiler} exited with {s}");
            Compiled(None)
        }
        Err(e) => {
            eprintln!("skipping: couldn't run {compiler}: {e}");
            Compiled(None)
        }
    }
}

/// Rewrites `local` in `function` to `value`, commits, and returns the
/// program's stdout both before and after.
fn rewrite_and_run(path: &Path, function: &str, local: &str, value: Value) -> (String, String) {
    let before = Command::new(path).output().unwrap();
    let before = String::from_utf8_lossy(&before.stdout).trim().to_string();

    let mut exe = Executable::open_any(path).unwrap();
    assert!(
        !exe.info().is_rust,
        "a C/C++ binary must not look like Rust"
    );
    exe.local(function, local).unwrap().set(value).unwrap();
    exe.commit().unwrap();

    let after = Command::new(path).output().unwrap();
    let after = String::from_utf8_lossy(&after.stdout).trim().to_string();
    (before, after)
}

#[test]
fn a_c_function_s_local_can_be_rewritten() {
    let c = compile(
        "gcc",
        "c_demo",
        r#"
#include <stdio.h>

__attribute__((noinline))
int compute(void) {
    int a = 3;
    int b = 4;
    return a + b;
}

int main(void) {
    printf("compute=%d\n", compute());
    return 0;
}
"#,
    );
    let Some(path) = c.0.clone() else { return };

    let (before, after) = rewrite_and_run(&path, "compute", "a", Value::i32(100));
    assert_eq!(before, "compute=7");
    assert_eq!(after, "compute=104");
}

#[test]
fn a_cpp_namespaced_out_of_line_method_can_be_rewritten() {
    // Defined outside its namespace body: GCC/Clang emit this as a
    // declaration DIE (with the name) and a separate definition DIE (with
    // the code) linked by `DW_AT_specification` and carrying neither
    // `DW_AT_name` nor `DW_AT_linkage_name` of its own — the case
    // `read_function` has to resolve to name the function at all.
    let cpp = compile(
        "g++",
        "cpp_demo",
        r#"
#include <cstdio>

namespace demo {
    int compute();
}

int demo::compute() {
    int a = 3;
    int b = 4;
    return a + b;
}

int main() {
    printf("compute=%d\n", demo::compute());
    return 0;
}
"#,
    );
    let Some(path) = cpp.0.clone() else { return };

    let mut exe = Executable::open_any(&path).unwrap();
    let names: Vec<_> = exe.functions().iter().map(|f| f.name.clone()).collect();
    assert!(
        names.iter().any(|n| n == "demo::compute"),
        "expected a demangled, namespace-qualified name among {names:?}"
    );
    // The out-of-line definition's return type is on the *declaration* DIE,
    // not the definition — `recover()` resolving it is the same
    // decl-fallback this test is really about, exercised a second way.
    let recovered = exe.function("demo::compute").unwrap().recover().unwrap();
    assert!(
        recovered.starts_with("fn demo::compute() -> int"),
        "{recovered}"
    );
    drop(exe);

    let (before, after) = rewrite_and_run(&path, "demo::compute", "a", Value::i32(100));
    assert_eq!(before, "compute=7");
    assert_eq!(after, "compute=104");
}

#[test]
fn a_c_string_literal_static_can_be_read_and_rewritten() {
    // `const char *greeting = "...";` is a single pointer to NUL-terminated
    // bytes in `.rodata` — no separate length field like Rust's `&str`, so
    // the new string is re-terminated with `\0` at its own (shorter or
    // equal) length instead.
    let c = compile(
        "gcc",
        "c_string_demo",
        r#"
#include <stdio.h>

const char *greeting = "Hello, C!";

int main(void) {
    printf("greeting=%s\n", greeting);
    return 0;
}
"#,
    );
    let Some(path) = c.0.clone() else { return };

    let mut exe = Executable::open_any(&path).unwrap();
    assert_eq!(exe.string_static("greeting").unwrap(), "Hello, C!");

    exe.set_string("greeting", "Bye, C!").unwrap();
    exe.commit().unwrap();

    let after = Command::new(&path).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&after.stdout).trim(),
        "greeting=Bye, C!"
    );
}

#[test]
fn a_c_enum_static_can_be_read_and_rewritten_by_variant_name() {
    let c = compile(
        "gcc",
        "c_enum_demo",
        r#"
#include <stdio.h>

enum Color { RED, GREEN, BLUE };
enum Color color = GREEN;

int main(void) {
    const char *names[] = {"RED", "GREEN", "BLUE"};
    printf("color=%s\n", names[color]);
    return 0;
}
"#,
    );
    let Some(path) = c.0.clone() else { return };

    let mut exe = Executable::open_any(&path).unwrap();
    assert_eq!(exe.enum_static("color").unwrap(), "GREEN");

    exe.set_enum("color", "BLUE").unwrap();
    exe.commit().unwrap();

    let after = Command::new(&path).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&after.stdout).trim(), "color=BLUE");
}

#[test]
fn a_cpp_out_of_line_static_member_can_be_found_and_rewritten() {
    // `static int counter;` is declared inside the class and defined outside
    // it — the same declaration/definition split as an out-of-line method,
    // but for `DW_TAG_variable`: the definition DIE has the address but
    // neither the name nor the type, both only on the declaration.
    let cpp = compile(
        "g++",
        "cpp_static_demo",
        r#"
#include <cstdio>

namespace demo {
    class Thing {
    public:
        static int counter;
    };
    int Thing::counter = 42;
}

int main() {
    printf("counter=%d\n", demo::Thing::counter);
    return 0;
}
"#,
    );
    let Some(path) = cpp.0.clone() else { return };

    let before = Command::new(&path).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&before.stdout).trim(), "counter=42");

    let mut exe = Executable::open_any(&path).unwrap();
    let statics: Vec<_> = exe.variables().unwrap();
    let counter = statics
        .iter()
        .find(|v| v.name == "demo::Thing::counter")
        .unwrap_or_else(|| panic!("counter not found among {statics:?}"));
    assert_eq!(counter.ty, "int");
    exe.set_static("demo::Thing::counter", Value::i32(999))
        .unwrap();
    exe.commit().unwrap();

    let after = Command::new(&path).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&after.stdout).trim(), "counter=999");
}

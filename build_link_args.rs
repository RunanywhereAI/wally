// The link-line filter `build.rs` applies to the kit's CMake `commandFragments`.
//
// A separate file with no dependencies, so `build.rs` and
// `tests/test_wally_build_link_args.rs` can both compile it: a build script's own
// `#[cfg(test)]` module is never run by `cargo test`.

/// Drop the arguments a compiler driver needs and a linker does not, keeping
/// the ones whose value is a separate argument out of the same list.
///
/// `split_fragment` gives "-isystem /dir" back as two entries, and a bare
/// directory is a link input: dropping the flag and keeping the path is what
/// turned a `CXXFLAGS` of `-nostdinc++ -isystem ${SDKROOT}/usr/include/c++/v1
/// --sysroot=${SDKROOT}` into `ld: file cannot be mmap()ed ... usr/include/c++/v1`.
/// The same shape hides `-I`, `-F`, `-L`'s compile-only siblings and the
/// `--sysroot=<dir>` spelling, which takes its value inside the argument and
/// so leaked on its own.
pub fn link_args_from(chunk: Vec<String>) -> Vec<String> {
    let mut kept = Vec::with_capacity(chunk.len());
    let mut rest = chunk.into_iter();
    while let Some(arg) = rest.next() {
        if TAKES_SEPARATE_OPERAND.contains(&arg.as_str()) {
            // Drop the flag and the argument it eats, whatever it looks like.
            rest.next();
            continue;
        }
        if is_compile_only(&arg) {
            continue;
        }
        kept.push(arg);
    }
    kept
}

/// Compiler flags whose value arrives as the next argument. A pathlib entry
/// here never reaches the linker, and neither does its operand.
const TAKES_SEPARATE_OPERAND: [&str; 6] = [
    "-isystem",
    "-I",
    "-F",
    "-iframework",
    "-iquote",
    "-idirafter",
];

/// GCC-style drivers get CMAKE_CXX_FLAGS on the link line too ("-O3 -DNDEBUG");
/// harmless to a driver, fatal once passed straight to ld (the Swift host's
/// -Xlinker path). Keep only what linking needs.
pub fn is_compile_only(arg: &str) -> bool {
    if arg.starts_with("-Wl,") {
        return false;
    }
    if let Some(msvc) = arg.strip_prefix('/') {
        return is_msvc_compile_only(msvc);
    }
    if matches!(arg, "-MD" | "-MDd" | "-MT" | "-MTd") {
        return true;
    }
    [
        "-D",
        "-U",
        "-I",
        "-O",
        "-g",
        "-W",
        "-std=",
        "-isystem",
        "-pedantic",
        // A compile-only sysroot is spelled with the value inside the
        // argument, so it has no separate operand to drop with it.
        "--sysroot",
        "-nostdinc",
    ]
    .iter()
    .any(|p| arg.starts_with(p))
}

/// MSVC spells CMAKE_CXX_FLAGS with `/` (`/DWIN32 /EHsc /O2 /Ob2 /DNDEBUG`), and
/// `link.exe` warns LNK4044 on each one it is handed. `/D` is a define unless it
/// is one of the linker's own `/D…` options.
pub fn is_msvc_compile_only(opt: &str) -> bool {
    const LINKER_D: [&str; 11] = [
        "DEBUG",
        "DEBUGTYPE",
        "DEF",
        "DEFAULTLIB",
        "DELAY",
        "DELAYLOAD",
        "DELAYSIGN",
        "DEPENDENTLOADFLAG",
        "DLL",
        "DRIVER",
        "DYNAMICBASE",
    ];
    if let Some(define) = opt.strip_prefix('D') {
        let name = define.split([':', '=']).next().unwrap_or(define);
        let head = format!("D{name}").to_ascii_uppercase();
        return !LINKER_D.iter().any(|l| head == *l);
    }
    matches!(
        opt,
        "GR" | "GR-" | "MD" | "MDd" | "MT" | "MTd" | "Zi" | "Z7" | "utf-8" | "bigobj" | "MP"
    ) || opt.starts_with("EH")
        || opt.starts_with("std:")
        || (opt.starts_with('O') && opt.len() <= 3 && !opt.contains(':'))
        || (opt.len() == 2 && opt.starts_with('W') && opt.as_bytes()[1].is_ascii_digit())
}

/// A file API fragment can hold several arguments ("-framework IOKit",
/// "kernel32.lib user32.lib"); CMake double-quotes an argument with spaces.
pub fn split_fragment(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in text.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut current));
                    any = false;
                }
            }
            c => {
                current.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(current);
    }
    out
}

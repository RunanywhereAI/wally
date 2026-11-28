//! The link-line filter `build.rs` applies to the kit's CMake `commandFragments`.
//!
//! The filter lives in `build_link_args.rs` because a build script's own
//! `#[cfg(test)]` module is never run by `cargo test`; both sides compile that file.
//!
//! The regression these exist for: a `CXXFLAGS` of
//! `-nostdinc++ -isystem <sdk>/usr/include/c++/v1 --sysroot=<sdk>` reached the kit's
//! CMake configure, became `CMAKE_CXX_FLAGS`, and CMake put it on the link line too.
//! `split_fragment` returns `-isystem` and its directory as two arguments, so the
//! filter dropped the flag and kept the bare directory — which the linker reads as
//! an input file and dies on with
//! `ld: file cannot be mmap()ed, errno=22 ... /usr/include/c++/v1`.

#![allow(dead_code)]

#[path = "../build_link_args.rs"]
mod build_link_args;

use build_link_args::{is_compile_only, is_msvc_compile_only, link_args_from, split_fragment};

const SDKROOT: &str = "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk";

fn kept(flags: &str) -> Vec<String> {
    link_args_from(split_fragment(flags))
}

/// The exact string that broke the build, dropped in full.
#[test]
fn a_compile_only_sysroot_never_reaches_the_linker() {
    let flags = format!("-nostdinc++ -isystem {SDKROOT}/usr/include/c++/v1 --sysroot={SDKROOT}");
    assert!(
        kept(&flags).is_empty(),
        "compile-only flags must not become link inputs, got {:?}",
        kept(&flags)
    );
}

/// Every include flag whose value is a separate argument takes its directory
/// with it. Missing one spelling is exactly the shape of the bug.
#[test]
fn every_operand_taking_include_flag_drops_its_directory() {
    for flag in [
        "-isystem",
        "-I",
        "-F",
        "-iframework",
        "-iquote",
        "-idirafter",
    ] {
        // A real link argument trails the pair, so "nothing left" is a pass,
        // not an empty-input fluke.
        let flags = format!("{flag} /some/include/dir -Wl,-rpath,/keep");
        assert_eq!(
            kept(&flags),
            vec!["-Wl,-rpath,/keep".to_string()],
            "{flag} left its operand behind on the link line"
        );
    }
}

/// `-nostdinc++` carries no operand but is still compile-only.
#[test]
fn nostdinc_is_dropped() {
    assert!(is_compile_only("-nostdinc++"));
    assert!(is_compile_only("-nostdinc"));
}

/// The `--sysroot=<dir>` spelling keeps its value inside the argument, so it
/// leaks on its own even once operand-taking flags are paired.
#[test]
fn the_dot_spelling_of_sysroot_is_dropped() {
    assert!(is_compile_only(&format!("--sysroot={SDKROOT}")));
    assert_eq!(
        kept(&format!("--sysroot={SDKROOT}")),
        Vec::<String>::new(),
        "an equals-form sysroot must not survive on its own"
    );
}

/// What linking actually needs still comes through.
#[test]
fn linking_arguments_survive() {
    let flags = "-O3 -DNDEBUG -isystem /skip -Wl,-rpath,/keep /keep/libfoo.a \
                 -framework IOKit -lc++ -Wl,-force_load,/keep/libbar.a";
    assert_eq!(
        kept(flags),
        vec![
            "-Wl,-rpath,/keep".to_string(),
            "/keep/libfoo.a".to_string(),
            "-framework".to_string(),
            "IOKit".to_string(),
            "-lc++".to_string(),
            "-Wl,-force_load,/keep/libbar.a".to_string(),
        ]
    );
}

/// A quoted fragment is one argument: its spaces are not separators, so a path
/// with a space in it reaches `link_args_from` whole.
#[test]
fn a_quoted_include_path_survives_split_fragment_intact() {
    assert_eq!(
        split_fragment(&format!("-isystem \"{SDKROOT}/usr/include/c++/v1\" -O2")),
        vec![
            "-isystem".to_string(),
            format!("{SDKROOT}/usr/include/c++/v1"),
            "-O2".to_string(),
        ]
    );
}

/// `-D` is a define at compile time and a linker-switch prefix otherwise, so
/// the bare spelling drops while the linker's own `/D…` names do not.
#[test]
fn msvc_linker_switches_are_not_mistaken_for_defines() {
    for keep in ["DEBUG", "DLL", "DEF:out.def", "DYNAMICBASE"] {
        assert!(
            !is_msvc_compile_only(keep),
            "/{keep} is a linker switch and must survive"
        );
    }
    for drop in [
        "DWIN32", "D_DEBUG", "EHsc", "GR-", "O2", "Zi", "MD", "utf-8",
    ] {
        assert!(is_msvc_compile_only(drop), "/{drop} is compile-only");
    }
}

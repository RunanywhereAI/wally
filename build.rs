//! Build-time wiring between the Rust crate, `versions.toml` and the CMake-resolved
//! SDK kit.
//!
//! CMake owns the kit: it finds it (or fetches it), checks the pins, and works out
//! the platform link closure. At configure time it writes
//! `build/generated/wally-build.env` (see cmake/WallyRust.cmake). This script reads
//! that file — never the command line — for:
//!
//! - `KIT_IDL_DIR`: the kit's `share/runanywhere/idl`. The Rust message types are
//!   generated from those exact `.proto` files by prost over a protox (pure Rust)
//!   compile, after the directory's SCHEMA_LOCK hash is checked against the pin in
//!   versions.toml. No protoc runs and nothing generated is committed.
//! - `HAS_*`: the engine/component capability flags the C++ build got as
//!   `WALLY_HAS_*` compile definitions; each becomes `cfg(wally_has_*)`.
//! - `DEFAULT_MODEL_ID`, `CONSOLE_*`: exported to the crate as compile-time env
//!   values. The console endpoints are required configure inputs; a build with
//!   none (CI on a fork pull request) exports empty values and resolves no
//!   default console at runtime. They live in the build tree and are never
//!   printed.
//! - `CMAKE_FILE_API_REPLY` / `LINK_PROBE_TARGET`: where CMake recorded the link
//!   line of `wally_link_probe` — the kit closure the C++ `wally` executable had.
//!   The static library needs none of it; every binary cargo links does.
//!
//! Point `WALLY_BUILD_ENV` at another file to use a different CMake build dir.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    println!("cargo:rerun-if-env-changed=WALLY_BUILD_ENV");
    println!("cargo:rerun-if-changed=versions.toml");
    println!("cargo:rerun-if-changed=build.rs");

    let versions = read_versions(&manifest.join("versions.toml"));
    let product = versions
        .get("version")
        .expect("versions.toml is missing the product version");
    let cargo_version = env::var("CARGO_PKG_VERSION").unwrap();
    assert_eq!(
        product, &cargo_version,
        "Cargo.toml version {cargo_version} does not match versions.toml version {product}; \
         bump them together"
    );
    println!("cargo:rustc-env=WALLY_VERSION={product}");
    println!(
        "cargo:rustc-env=WALLY_PINNED_SDK_VERSION={}",
        versions
            .get("kit_version")
            .expect("versions.toml is missing kit_version")
    );
    // `wally about`/`wally version` show the pinned IDL schema (RUNANYWHERE_IDL_VERSION /
    // RUNANYWHERE_IDL_SCHEMA_SHA256 / RUNANYWHERE_IDL_PROTOC_VERSION in the C++ build, baked
    // from schema_lock.h). versions.toml is the same pin these macros are generated from, so
    // export it the same way as the other pins above instead of bridging the C header.
    for key in ["idl_version", "idl_schema_sha256", "idl_protoc_version"] {
        println!(
            "cargo:rustc-env=WALLY_{}={}",
            key.to_ascii_uppercase(),
            versions
                .get(key)
                .unwrap_or_else(|| panic!("versions.toml is missing {key}"))
        );
    }

    let env_file = env::var_os("WALLY_BUILD_ENV")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("build/generated/wally-build.env"));
    println!("cargo:rerun-if-changed={}", env_file.display());
    let build_env = match fs::read_to_string(&env_file) {
        Ok(text) => parse_env(&text),
        Err(_) => {
            // CMake owns the kit: discovery, auto-fetch, pin checks and the link
            // closure. An IDE's first sync runs bare `cargo build` without ever
            // configuring CMake, so kick it once from here. The fetched kit and
            // the generated env file persist, so later builds never re-enter.
            self_configure(&manifest, &env_file);
            let text = fs::read_to_string(&env_file).unwrap_or_else(|e| {
                panic!(
                    "{} still missing after configure: {e}. The kit fetch needs \
                     `gh` signed in (`gh auth login`), or point WALLY_BUILD_ENV \
                     at the wally-build.env of another build dir.",
                    env_file.display()
                )
            });
            parse_env(&text)
        }
    };

    // Capability flags → cfg(wally_has_*), declared so check-cfg knows them.
    const CAPABILITIES: &[&str] = &[
        "LLAMACPP", "ONNX", "SHERPA", "MLX", "CLOUD", "NEURT", "QHEXRT", "RAG", "SERVER",
    ];
    for cap in CAPABILITIES {
        let name = format!("wally_has_{}", cap.to_ascii_lowercase());
        println!("cargo::rustc-check-cfg=cfg({name})");
        if build_env.get(&format!("HAS_{cap}")).map(String::as_str) == Some("1") {
            println!("cargo:rustc-cfg={name}");
        }
    }

    let default_model = build_env
        .get("DEFAULT_MODEL_ID")
        .filter(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| "glm-5.3-flash".to_string());
    println!("cargo:rustc-env=WALLY_DEFAULT_MODEL_ID={default_model}");
    // The console endpoints this binary talks to. Required configure inputs
    // (CMakeLists.txt); CI passes empty values for fork pull requests, which
    // WALLY_CONSOLE_API_URL can still override at runtime.
    for key in [
        "CONSOLE_API_URL",
        "CONSOLE_WEB_ORIGIN",
        "CONSOLE_WEB_ORIGIN_ALT",
    ] {
        let value = build_env.get(key).cloned().unwrap_or_default();
        println!("cargo:rustc-env=WALLY_{key}={value}");
    }

    let idl = PathBuf::from(
        build_env
            .get("KIT_IDL_DIR")
            .unwrap_or_else(|| panic!("{} has no KIT_IDL_DIR", env_file.display())),
    );
    generate_proto(&idl, &versions);

    link_native(&build_env);
}

/// Run the CMake configure that writes the build env file. Only when it is
/// absent: a normal flow (CMake driving cargo) never lands here, and a failed
/// fetch leaves the panic above to explain why. When the env path follows the
/// `<build_dir>/generated/wally-build.env` contract, its build dir is the one
/// configured; anything else points at a tree we cannot configure, so the
/// default build dir is the best guess. Ninja is named only when that dir is
/// new; CMake refuses to change an existing dir's generator.
fn self_configure(manifest: &Path, env_file: &Path) {
    let build_dir = env_file
        .parent()
        .filter(|p| p.ends_with("generated"))
        .and_then(|generated| generated.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest.join("build"));
    let mut cmd = Command::new("cmake");
    cmd.arg("-B").arg(&build_dir);
    if !build_dir.join("CMakeCache.txt").exists() {
        cmd.arg("-G").arg("Ninja");
    }
    let status = cmd.current_dir(manifest).status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => panic!(
            "cmake configure failed ({s}); run it manually for the full output:\
             \n  cmake -B build -G Ninja"
        ),
        Err(_) => panic!("cmake not found on PATH; install it to build wally"),
    }
}

/// `key = "value"` lines from versions.toml (flat by design; see its header).
fn read_versions(path: &Path) -> BTreeMap<String, String> {
    let text = fs::read_to_string(path).expect("cannot read versions.toml");
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        if let Some((key, rest)) = line.split_once('=') {
            let rest = rest.trim();
            if let Some(value) = rest.strip_prefix('"').and_then(|r| r.split_once('"')) {
                out.entry(key.trim().to_string())
                    .or_insert_with(|| value.0.to_string());
            }
        }
    }
    out
}

fn parse_env(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| {
            (
                k.trim().to_string(),
                v.trim_end_matches(['\r', '\n']).to_string(),
            )
        })
        .collect()
}

/// `\r\n` → `\n`; any other byte, lone `\r` included, is kept.
fn crlf_to_lf(bytes: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Verify the kit's IDL against the pin, then generate `runanywhere.v1` types.
///
/// IDL_SCHEMA_SHA256 is sha256 over "<basename>\n<sha256-of-contents>\n" for every
/// idl/*.proto in C-locale basename order (the SDK's idl/codegen/schema_lock.sh).
fn generate_proto(idl: &Path, versions: &BTreeMap<String, String>) {
    println!("cargo:rerun-if-changed={}", idl.display());
    let mut protos: Vec<PathBuf> = fs::read_dir(idl)
        .unwrap_or_else(|e| panic!("cannot read kit IDL dir {}: {e}", idl.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "proto"))
        .collect();
    protos.sort_by(|a, b| {
        a.file_name()
            .unwrap()
            .as_encoded_bytes()
            .cmp(b.file_name().unwrap().as_encoded_bytes())
    });

    let mut lock = Sha256::new();
    for proto in &protos {
        // The Windows kits ship their .proto files with CRLF line endings;
        // the lock is defined over the LF text the SDK hashed.
        let contents = crlf_to_lf(fs::read(proto).unwrap());
        let name = proto.file_name().unwrap().to_str().unwrap();
        lock.update(format!("{name}\n{}\n", hex::encode(Sha256::digest(&contents))).as_bytes());
    }
    let actual = hex::encode(lock.finalize());
    let pinned = versions
        .get("idl_schema_sha256")
        .expect("versions.toml is missing idl_schema_sha256");
    assert_eq!(
        &actual,
        pinned,
        "the kit IDL at {} does not match versions.toml (kit {actual}, pin {pinned}). \
         Consume the kit that matches the pin, or bump the pin after a schema change. \
         wally never regenerates the schema itself.",
        idl.display()
    );

    let fds = protox::compile(&protos, [idl]).expect("protox could not compile the kit IDL");
    prost_build::Config::new()
        .enable_type_names()
        .compile_fds(fds)
        .expect("prost-build failed on the kit IDL");
}

/// Hand the kit's link line to every artifact cargo itself links: integration
/// tests, unit-test harnesses and the binary. CMake computed it for
/// `wally_link_probe` (cmake/WallyRust.cmake); its file API reply records the
/// fragments in link order.
fn link_native(build_env: &BTreeMap<String, String>) {
    let (Some(reply), Some(target)) = (
        build_env
            .get("CMAKE_FILE_API_REPLY")
            .filter(|p| !p.is_empty()),
        build_env.get("LINK_PROBE_TARGET").filter(|p| !p.is_empty()),
    ) else {
        return;
    };
    let config = build_env
        .get("LINK_PROBE_CONFIG")
        .cloned()
        .unwrap_or_default();
    let reply = Path::new(reply);
    println!("cargo:rerun-if-changed={}", reply.display());
    let args = probe_link_args(reply, target, &config);
    for arg in &args {
        println!("cargo:rustc-link-arg={arg}");
    }
    // The Swift MLX host (scripts/build/build-mlx.sh) links the static library
    // itself and needs the same list; CMake names where to leave it.
    println!("cargo:rerun-if-env-changed=WALLY_NATIVE_LINK_ARGS_OUT");
    if let Some(out) = env::var_os("WALLY_NATIVE_LINK_ARGS_OUT") {
        let mut text = args.join("\n");
        text.push('\n');
        fs::write(&out, text)
            .unwrap_or_else(|e| panic!("cannot write {}: {e}", PathBuf::from(&out).display()));
    }
    // The kit is C++; CMake links through the C++ driver, which adds the C++
    // runtime implicitly. cargo links with the C driver, so name it.
    match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") | Ok("ios") => println!("cargo:rustc-link-arg=-lc++"),
        Ok("linux") => {
            println!("cargo:rustc-link-arg=-lstdc++");
            // Kit 0.20.39's libarchive references bz2, and its Sherpa prebuilt
            // references glibc 2.38 / GLIBCXX_3.4.32. Name the compression
            // libraries; package-wally.sh bundles whichever the binary actually
            // needs. --allow-shlib-undefined keeps a link on an older host from
            // dying on Sherpa's versioned symbols. The bottle still only starts
            // where those symbols exist (Ubuntu 24.04).
            println!("cargo:rustc-link-arg=-Wl,--allow-shlib-undefined");
            for lib in ["brotlienc", "brotlidec", "zstd", "bz2"] {
                println!("cargo:rustc-link-arg=-l{lib}");
            }
            // aarch64 static archives reference __stack_chk_guard and the
            // compiler's outline-atomics helpers. Name libc and libgcc again
            // after the kit archives. x86-64 reaches the stack guard through
            // TLS and emits no outline atomics.
            if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
                println!("cargo:rustc-link-arg=-lgcc");
                println!("cargo:rustc-link-arg=-lc");
            }
        }
        _ => {}
    }
}

include!("build_link_args.rs");

fn read_json(path: &Path) -> serde_json::Value {
    let text = fs::read_to_string(path).unwrap_or_else(|e| {
        panic!(
            "cannot read {}: {e} (re-run the CMake configure)",
            path.display()
        )
    });
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{} is not JSON: {e}", path.display()))
}

fn probe_link_args(reply: &Path, target: &str, config: &str) -> Vec<String> {
    let mut indexes: Vec<PathBuf> = fs::read_dir(reply)
        .unwrap_or_else(|e| {
            panic!(
                "no CMake file API reply at {}: {e}. Re-run the CMake configure.",
                reply.display()
            )
        })
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("index-"))
        })
        .collect();
    indexes.sort();
    let index = read_json(
        indexes
            .last()
            .expect("the CMake file API reply has no index"),
    );
    let codemodel_file = index["reply"]["codemodel-v2"]["jsonFile"]
        .as_str()
        .expect("the CMake file API reply has no codemodel-v2");
    let codemodel = read_json(&reply.join(codemodel_file));
    let configurations = codemodel["configurations"]
        .as_array()
        .expect("codemodel without configurations");
    let configuration = configurations
        .iter()
        .find(|c| c["name"].as_str() == Some(config))
        .or_else(|| configurations.first())
        .expect("codemodel without a configuration");
    let target_file = configuration["targets"]
        .as_array()
        .and_then(|targets| targets.iter().find(|t| t["name"].as_str() == Some(target)))
        .and_then(|t| t["jsonFile"].as_str())
        .unwrap_or_else(|| panic!("the CMake codemodel has no target {target}"));
    let target_json = read_json(&reply.join(target_file));
    let fragments = target_json["link"]["commandFragments"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut args = Vec::new();
    for fragment in &fragments {
        if let Some(text) = fragment["fragment"].as_str() {
            args.extend(link_args_from(split_fragment(text)));
        }
    }
    args
}

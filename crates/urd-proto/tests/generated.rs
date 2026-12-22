//! The generated code in `src/generated` is what the definitions in `proto` give: it is
//! generated again here, with a protobuf compiler written in Rust, and compared byte for
//! byte. So the build never needs a system `protoc`, and a change to a definition that is
//! not followed by the generated code fails this test.
//!
//! After a change to a definition, run this test with `URD_PROTO_WRITE=1` to write the new
//! generated code, then read the difference.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test: a failure to generate is a failure of the test"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "the definitions and the generated code are files of the source tree"
)]

use std::path::{Path, PathBuf};

/// The definitions of the service and of the values it shares with the errors, as their
/// names under `proto`.
const SERVICE: &[&str] = &["urd/repo/v1/types.proto", "urd/repo/v1/repo.proto"];

/// The definitions of the errors. They are never a call's message, so they are generated
/// without the borrowed views and the JSON encoding the service needs: a Connect error
/// carries its detail as protobuf bytes, whatever the encoding of the call. Their code goes
/// in a module of its own, beside the service's.
const ERRORS: &[&str] = &["urd/repo/v1/error.proto"];

/// The file each generation writes: one for the package.
const PACKAGE_FILE: &str = "urd.repo.v1.rs";

/// The generated files kept in the source tree, and the definitions each is generated from.
const KEPT: &[(&str, &[&str])] = &[("repo.rs", SERVICE), ("error.rs", ERRORS)];

/// The descriptors of every definition, written into `out`.
fn descriptors(out: &Path) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let all: Vec<&str> = SERVICE.iter().chain(ERRORS).copied().collect();
    let descriptors = protox::Compiler::new([root.join("proto")])
        .expect("the compiler starts")
        .include_imports(true)
        .include_source_info(true)
        .open_files(all)
        .expect("the definitions compile")
        .encode_file_descriptor_set();
    std::fs::create_dir_all(out).unwrap();
    let set = out.join("descriptors.binpb");
    std::fs::write(&set, descriptors).unwrap();
    set
}

/// The code of the service, generated into `out`.
fn generate_service(set: &Path, out: &Path) -> String {
    connectrpc_build::Config::new()
        .descriptor_set(set)
        .files(SERVICE)
        .file_per_package(true)
        .gate_client_feature(true)
        .emit_register_fn(false)
        .emit_rerun_directives(false)
        .out_dir(out)
        .compile()
        .expect("the code of the service generates");
    std::fs::read_to_string(out.join(PACKAGE_FILE)).unwrap()
}

/// The values the errors share with the service, which the code of the errors names where
/// the code of the service has them.
const SHARED: &[&str] = &[
    "Empty",
    "ContentInfo",
    "Workspace",
    "Ref",
    "RefRules",
    "Moves",
];

/// The code of the errors, generated into `out`.
fn generate_errors(set: &Path, out: &Path) -> String {
    let mut config = buffa_build::Config::new();
    for name in SHARED {
        config = config.extern_path(format!(".urd.repo.v1.{name}"), format!("crate::v1::{name}"));
    }
    config
        .descriptor_set(set)
        .files(ERRORS)
        .file_per_package(true)
        .generate_views(false)
        .generate_json(false)
        .out_dir(out)
        .compile()
        .expect("the code of the errors generates");
    std::fs::read_to_string(out.join(PACKAGE_FILE)).unwrap()
}

/// Text with every line ending as `\n`: a checkout on Windows may end lines with `\r\n`.
fn lines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

#[test]
fn the_generated_code_is_that_of_the_definitions() {
    let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("urd-proto-generated");
    let set = descriptors(&out);
    let fresh = [
        generate_service(&set, &out.join("service")),
        generate_errors(&set, &out.join("errors")),
    ];
    let generated = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("generated");
    let write = std::env::var_os("URD_PROTO_WRITE").is_some();
    for ((name, _), fresh) in KEPT.iter().zip(fresh) {
        let path = generated.join(name);
        if write {
            std::fs::create_dir_all(&generated).unwrap();
            std::fs::write(&path, &fresh).unwrap();
        }
        let kept = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            lines(&kept) == lines(&fresh),
            "src/generated/{name} is not what the definitions give: run this test with \
             URD_PROTO_WRITE=1 to write it again"
        );
    }
}

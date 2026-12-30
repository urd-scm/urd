//! The generated code of the admin service, `src/generated/admin.rs`, is what its definition
//! in `proto` gives: it is generated again here, with a protobuf compiler written in Rust,
//! and compared byte for byte, as `urd-proto` does for the repository's service.
//!
//! After a change to the definition, run this test with `URD_PROTO_WRITE=1` to write the new
//! generated code, then read the difference.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test: a failure to generate is a failure of the test"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "the definition and the generated code are files of the source tree"
)]

use std::path::{Path, PathBuf};

/// The definition of the service, as its name under `proto`.
const SERVICE: &[&str] = &["urd/admin/v1/admin.proto"];

/// The file the generation writes: one for the package.
const PACKAGE_FILE: &str = "urd.admin.v1.rs";

/// Text with every line ending as `\n`: a checkout on Windows may end lines with `\r\n`.
fn lines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

#[test]
fn the_generated_code_is_that_of_the_definition() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("urdd-generated");
    std::fs::create_dir_all(&out).unwrap();
    let descriptors = protox::Compiler::new([root.join("proto")])
        .expect("the compiler starts")
        .include_imports(true)
        .include_source_info(true)
        .open_files(SERVICE)
        .expect("the definition compiles")
        .encode_file_descriptor_set();
    let set = out.join("descriptors.binpb");
    std::fs::write(&set, descriptors).unwrap();
    connectrpc_build::Config::new()
        .descriptor_set(&set)
        .files(SERVICE)
        .file_per_package(true)
        .emit_register_fn(false)
        .emit_rerun_directives(false)
        .out_dir(&out)
        .compile()
        .expect("the code of the service generates");
    let fresh = std::fs::read_to_string(out.join(PACKAGE_FILE)).unwrap();
    let kept_path = root.join("src").join("generated").join("admin.rs");
    if std::env::var_os("URD_PROTO_WRITE").is_some() {
        std::fs::write(&kept_path, &fresh).unwrap();
    }
    let kept = std::fs::read_to_string(&kept_path).unwrap_or_default();
    assert!(
        lines(&kept) == lines(&fresh),
        "src/generated/admin.rs is not what the definition gives: run this test with \
         URD_PROTO_WRITE=1 to write it again"
    );
}

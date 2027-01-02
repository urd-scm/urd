//! The generated code of the admin service, `src/generated/admin.rs`, of the cluster's,
//! `src/generated/cluster.rs`, of the metadata's, `src/generated/meta.rs`, and of the
//! store's, `src/generated/store.rs`, is what their
//! definitions in `proto` give: it is generated again here, with a protobuf compiler written
//! in Rust, and compared byte for byte, as `urd-proto` does for the repository's service.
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

/// Each definition, as its name under `proto`; the file the generation writes for its
/// package; and the file of the source tree that keeps it.
const SERVICES: &[(&str, &str, &str)] = &[
    ("urd/admin/v1/admin.proto", "urd.admin.v1.rs", "admin.rs"),
    (
        "urd/cluster/v1/cluster.proto",
        "urd.cluster.v1.rs",
        "cluster.rs",
    ),
    ("urd/meta/v1/meta.proto", "urd.meta.v1.rs", "meta.rs"),
    ("urd/store/v1/store.proto", "urd.store.v1.rs", "store.rs"),
];

/// Text with every line ending as `\n`: a checkout on Windows may end lines with `\r\n`.
fn lines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

#[test]
fn the_generated_code_is_that_of_the_definition() {
    for (service, package_file, kept) in SERVICES {
        generated_again(service, package_file, kept);
    }
}

/// Generates the code of the definition `service` again, into the file `package_file`, and
/// compares it with `src/generated/<kept>`.
fn generated_again(service: &str, package_file: &str, kept: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("urdd-generated");
    std::fs::create_dir_all(&out).unwrap();
    let descriptors = protox::Compiler::new([root.join("proto")])
        .expect("the compiler starts")
        .include_imports(true)
        .include_source_info(true)
        .open_files([service])
        .expect("the definition compiles")
        .encode_file_descriptor_set();
    let set = out.join("descriptors.binpb");
    std::fs::write(&set, descriptors).unwrap();
    connectrpc_build::Config::new()
        .descriptor_set(&set)
        .files(&[service])
        .file_per_package(true)
        .emit_register_fn(false)
        .emit_rerun_directives(false)
        .out_dir(&out)
        .compile()
        .expect("the code of the service generates");
    let fresh = std::fs::read_to_string(out.join(package_file)).unwrap();
    let kept_path = root.join("src").join("generated").join(kept);
    if std::env::var_os("URD_PROTO_WRITE").is_some() {
        std::fs::write(&kept_path, &fresh).unwrap();
    }
    let kept_text = std::fs::read_to_string(&kept_path).unwrap_or_default();
    assert!(
        lines(&kept_text) == lines(&fresh),
        "src/generated/{kept} is not what the definition gives: run this test with \
         URD_PROTO_WRITE=1 to write it again"
    );
}

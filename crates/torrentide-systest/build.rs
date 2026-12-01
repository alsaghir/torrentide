//! Generates the protocol types from the vendored Slint system-testing schema, without `protoc`.

use std::{env, path::PathBuf};

fn main() {
    let proto_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("set by Cargo")).join("proto");
    let schema = proto_dir.join("slint_systest.proto");
    println!("cargo::rerun-if-changed={}", schema.display());
    let descriptors =
        protox::compile([&schema], [&proto_dir]).expect("slint_systest.proto compiles");
    prost_build::Config::new()
        .compile_fds(descriptors)
        .expect("Rust code generated from slint_systest.proto");
}

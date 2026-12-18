//! The release image must build with the toolchain CI tests with.
//!
//! The Dockerfile's build stage pins a `rust:<version>` image and sets
//! `RUSTUP_TOOLCHAIN`; `rust-toolchain.toml` pins what CI uses. If the image
//! tag moves alone (as a Dependabot bump does), rustup quietly downloads the
//! old toolchain at build time and the new compiler is never used.

use std::path::Path;

fn read(rel: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}

fn after<'a>(text: &'a str, prefix: &str) -> Vec<&'a str> {
    text.lines().filter_map(|l| l.trim().strip_prefix(prefix)).collect()
}

#[test]
fn release_image_uses_the_tested_toolchain() {
    let toml = read("rust-toolchain.toml");
    let channel = after(&toml, "channel = ")
        .first()
        .map(|v| v.trim_matches('"'))
        .expect("rust-toolchain.toml has a channel")
        .to_string();

    let docker = read("Dockerfile");
    let images: Vec<&str> =
        after(&docker, "FROM rust:").into_iter().map(|rest| rest.split(['-', '@', ' ']).next().unwrap_or("")).collect();
    assert!(!images.is_empty(), "the Dockerfile builds from a rust: image");
    for image in &images {
        assert_eq!(*image, channel, "Dockerfile's rust image and rust-toolchain.toml differ");
    }

    let pinned = after(&docker, "ENV RUSTUP_TOOLCHAIN=");
    assert_eq!(pinned, vec![channel.as_str()], "Dockerfile's RUSTUP_TOOLCHAIN and rust-toolchain.toml differ");
}

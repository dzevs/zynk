#![cfg(target_os = "linux")]

use std::{fs::File, path::PathBuf};

#[path = "../src/build_sha.rs"]
mod build_sha;
#[path = "../src/platform/linux_elf.rs"]
mod linux_elf;
#[path = "../src/platform/linux_image_record.rs"]
mod record;
#[path = "../src/protocol/version.rs"]
mod version;

#[test]
fn linux_image_metadata_matches_built_artifact() {
    let override_path = std::env::var_os("ZYNK_TEST_LINUX_IMAGE");
    let binary = override_path
        .as_ref()
        .map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_zynk")), PathBuf::from);
    let file = File::open(&binary).unwrap_or_else(|error| panic!("{}: {error}", binary.display()));
    let metadata = linux_elf::inspect_elf(&file)
        .unwrap_or_else(|error| panic!("{}: {error}", binary.display()));
    let sha = option_env!("ZYNK_BUILD_SHA").unwrap_or_default();
    assert_eq!(metadata.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(metadata.protocol, version::PROTOCOL_VERSION);
    assert_eq!(metadata.build_sha, sha);
    let clean = sha.strip_suffix("-dirty").unwrap_or(sha);
    assert_eq!(build_sha::attested_sha_problem(clean), None);
    if std::env::var_os("CI").is_some() {
        assert_eq!(sha, clean, "CI must build the exact clean commit");
    }
}

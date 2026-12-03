//! Non-executable metadata for reviewing a Linux image on Apple Silicon.

use std::{fs::File, io, path::Path};

#[cfg(target_os = "macos")]
#[path = "linux_elf.rs"]
mod elf_reader;
#[cfg(any(target_os = "linux", test))]
#[path = "linux_image_record.rs"]
mod record;
#[cfg(any(target_os = "linux", test))]
use record::{IMAGE_METADATA_LEN, MAGIC};

#[derive(Debug)]
pub(crate) struct ReviewedImage {
    pub(crate) bytes: File,
    pub(crate) sha256: String,
    pub(crate) build_sha: String,
}

#[cfg(target_os = "linux")]
pub(crate) fn review_install_override(_: Option<&Path>) -> io::Result<Option<ReviewedImage>> {
    Ok(None)
}

#[cfg(target_os = "macos")]
pub(crate) fn review_install_override(path: Option<&Path>) -> io::Result<Option<ReviewedImage>> {
    let path = path.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "set ZYNK_REMOTE_BINARY to a reviewed Linux x86-64 zynk image built from the same clean commit as this macOS client",
        )
    })?;
    darwin::open_reviewed_linux_image(path, crate::build_info::build_sha().unwrap_or_default())
        .map(Some)
}

#[cfg(target_os = "linux")]
#[used]
#[unsafe(export_name = "zynk_linux_image_metadata")]
#[unsafe(link_section = ".zynk.image")]
static LINUX_IMAGE_METADATA: [u8; IMAGE_METADATA_LEN] = encode_image_metadata(
    env!("CARGO_PKG_VERSION"),
    option_env!("ZYNK_BUILD_SHA"),
    crate::protocol::PROTOCOL_VERSION,
);

#[cfg(any(target_os = "linux", test))]
const fn encode_image_metadata(
    version: &str,
    sha: Option<&str>,
    protocol: u32,
) -> [u8; IMAGE_METADATA_LEN] {
    let mut record = [0; IMAGE_METADATA_LEN];
    let sha = match sha {
        Some(sha) => sha.as_bytes(),
        None => b"",
    };
    if version.len() > 32 || sha.len() > 64 {
        return record;
    }
    let mut i = 0;
    while i < MAGIC.len() {
        record[i] = MAGIC[i];
        i += 1;
    }
    let protocol = protocol.to_le_bytes();
    i = 0;
    while i < protocol.len() {
        record[8 + i] = protocol[i];
        i += 1;
    }
    i = 0;
    while i < version.len() {
        record[16 + i] = version.as_bytes()[i];
        i += 1;
    }
    i = 0;
    while i < sha.len() {
        record[48 + i] = sha[i];
        i += 1;
    }
    record
}

#[cfg(target_os = "macos")]
mod darwin {
    use std::fs::{File, Metadata, OpenOptions};
    use std::io::{self, Read, Seek};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::Path;

    use super::{elf_reader, ReviewedImage};

    const MAX_IMAGE_BYTES: u64 = 1024 * 1024 * 1024;

    fn invalid(message: impl Into<String>) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Linux remote image custody (ADR 0013): {}", message.into()),
        )
    }

    fn same_generation(a: &Metadata, b: &Metadata) -> bool {
        (a.dev(), a.ino(), a.len()) == (b.dev(), b.ino(), b.len())
            && (a.mtime(), a.mtime_nsec(), a.ctime(), a.ctime_nsec())
                == (b.mtime(), b.mtime_nsec(), b.ctime(), b.ctime_nsec())
    }

    pub(super) fn open_reviewed_linux_image(
        path: &Path,
        expected_sha: &str,
    ) -> io::Result<ReviewedImage> {
        // O_NONBLOCK ensures a supplied FIFO cannot hang before the fstat check.
        let source = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW)
            .open(path)
            .map_err(|error| {
                if error.raw_os_error() == Some(libc::ELOOP) {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "ZYNK_REMOTE_BINARY must not be a symbolic link: {}",
                            path.display()
                        ),
                    )
                } else {
                    error
                }
            })?;
        reviewed_image_from_open_file(source, expected_sha)
    }

    fn reviewed_image_from_open_file(
        source: File,
        expected_sha: &str,
    ) -> io::Result<ReviewedImage> {
        if let Some(problem) = crate::build_sha::attested_sha_problem(expected_sha) {
            return Err(invalid(format!(
                "local client source cannot be attested: {problem}"
            )));
        }
        let before = source.metadata()?;
        if !before.is_file() || !(1..=MAX_IMAGE_BYTES).contains(&before.len()) {
            return Err(invalid("expected a nonempty, bounded regular ELF file"));
        }
        let mut bytes = tempfile::tempfile()?;
        let copied = io::copy(&mut (&source).take(before.len() + 1), &mut bytes)?;
        if copied != before.len() || !same_generation(&before, &source.metadata()?) {
            return Err(invalid("the source changed while it was copied"));
        }

        bytes.rewind()?;
        let sha256 = crate::checksum::reader_sha256(&mut bytes)?;
        bytes.rewind()?;
        let metadata = elf_reader::inspect_elf(&bytes)?;
        if metadata.version != crate::build_info::BASE_VERSION
            || metadata.protocol != crate::protocol::PROTOCOL_VERSION
        {
            return Err(invalid("version or protocol doesn't match this client"));
        }
        let build_sha = metadata.build_sha;
        if let Some(problem) = crate::build_sha::attested_sha_problem(&build_sha) {
            return Err(invalid(format!(
                "Linux source cannot be attested: {problem}"
            )));
        }
        if build_sha != expected_sha {
            return Err(invalid(format!(
                "Linux source {build_sha} doesn't match this client ({expected_sha})"
            )));
        }
        bytes.rewind()?;
        Ok(ReviewedImage {
            bytes,
            sha256,
            build_sha,
        })
    }

    #[cfg(test)]
    mod tests {
        use std::io::Write as _;

        use super::super::{encode_image_metadata, IMAGE_METADATA_LEN};
        use super::*;
        use object::elf;

        const EXPECTED_SHA: &str = "0123456789012345678901234567890123456789";

        fn elf_fixture(record: [u8; IMAGE_METADATA_LEN]) -> Vec<u8> {
            let mut bytes = Vec::new();
            let push16 = |bytes: &mut Vec<u8>, value: u16| bytes.extend(value.to_le_bytes());
            let push32 = |bytes: &mut Vec<u8>, value: u32| bytes.extend(value.to_le_bytes());
            let push64 = |bytes: &mut Vec<u8>, value: u64| bytes.extend(value.to_le_bytes());
            bytes.extend(b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00");
            push16(&mut bytes, elf::ET_EXEC.0);
            push16(&mut bytes, elf::EM_X86_64.0);
            push32(&mut bytes, 1);
            for value in [0x1010, 64, 128] {
                push64(&mut bytes, value);
            }
            push32(&mut bytes, 0);
            for value in [64, 56, 1, 64, 3, 1] {
                push16(&mut bytes, value);
            }
            push32(&mut bytes, elf::PT_LOAD.0);
            push32(&mut bytes, elf::PF_R.0 | elf::PF_X.0);
            for value in [0, 0x1000, 0x1000, 120, 120, 4096] {
                push64(&mut bytes, value);
            }
            bytes.resize(192, 0);
            let names = b"\0.shstrtab\0.zynk.image\0";
            for (name, kind, offset, len) in [
                (1, elf::SHT_STRTAB, 320, names.len()),
                (11, elf::SHT_PROGBITS, 320 + names.len(), record.len()),
            ] {
                push32(&mut bytes, name);
                push32(&mut bytes, kind.0);
                for value in [0, 0, offset as u64, len as u64] {
                    push64(&mut bytes, value);
                }
                for value in [0, 0] {
                    push32(&mut bytes, value);
                }
                push64(&mut bytes, 1);
                push64(&mut bytes, 0);
            }
            bytes.extend(names);
            bytes.extend(record);
            bytes
        }

        fn image(sha: Option<&str>, protocol: u32) -> Vec<u8> {
            elf_fixture(encode_image_metadata(
                crate::build_info::BASE_VERSION,
                sha,
                protocol,
            ))
        }

        #[test]
        fn linux_remote_review_hashes_and_streams_the_open_image_after_replacement() {
            let root = tempfile::tempdir().unwrap();
            let source = root.path().join("image");
            let replacement = root.path().join("replacement");
            let reviewed = image(Some(EXPECTED_SHA), crate::protocol::PROTOCOL_VERSION);
            std::fs::write(&source, &reviewed).unwrap();
            std::fs::write(&replacement, b"not the reviewed ELF").unwrap();
            let held = File::open(&source).unwrap();
            std::fs::rename(replacement, &source).unwrap();
            let mut custody = reviewed_image_from_open_file(held, EXPECTED_SHA).unwrap();
            assert_eq!(custody.build_sha, EXPECTED_SHA);
            assert_eq!(
                custody.sha256,
                crate::checksum::reader_sha256(reviewed.as_slice()).unwrap()
            );
            let mut bytes = Vec::new();
            custody.bytes.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, reviewed);
        }

        #[test]
        fn linux_remote_review_refuses_foreign_missing_and_dirty_attestations() {
            for (data, reason) in [
                (b"not an ELF".to_vec(), "not an ELF64"),
                (image(None, crate::protocol::PROTOCOL_VERSION), "empty"),
                (
                    image(
                        Some(&format!("{EXPECTED_SHA}-dirty")),
                        crate::protocol::PROTOCOL_VERSION,
                    ),
                    "-dirty",
                ),
                (
                    image(Some(&"a".repeat(40)), crate::protocol::PROTOCOL_VERSION),
                    "doesn't match",
                ),
                (image(Some(EXPECTED_SHA), 0), "protocol"),
            ] {
                let mut source = tempfile::tempfile().unwrap();
                source.write_all(&data).unwrap();
                source.rewind().unwrap();
                let err = reviewed_image_from_open_file(source, EXPECTED_SHA).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                assert!(err.to_string().contains(reason), "{err}");
            }
        }

        #[test]
        fn linux_remote_review_rejects_oversized_elf_header_and_name_tables() {
            for (offset, encoded, reason) in [
                (60, u16::MAX.to_le_bytes().to_vec(), "header count"),
                (
                    224,
                    u64::MAX.to_le_bytes().to_vec(),
                    "oversized ELF section-name table",
                ),
            ] {
                let mut data = image(Some(EXPECTED_SHA), crate::protocol::PROTOCOL_VERSION);
                data[offset..offset + encoded.len()].copy_from_slice(&encoded);
                let mut source = tempfile::tempfile().unwrap();
                source.write_all(&data).unwrap();
                source.rewind().unwrap();
                let error = reviewed_image_from_open_file(source, EXPECTED_SHA).unwrap_err();
                assert!(error.to_string().contains(reason), "{error}");
            }
        }
    }
}

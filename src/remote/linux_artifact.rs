//! Non-executable metadata for reviewing a Linux image on Apple Silicon.

use std::{fs::File, io, path::Path};

#[derive(Debug)]
pub(super) struct ReviewedImage {
    pub(super) bytes: File,
    pub(super) sha256: String,
    pub(super) build_sha: String,
}

#[cfg(target_os = "linux")]
pub(super) fn review_install_override(_: Option<&Path>) -> io::Result<Option<ReviewedImage>> {
    Ok(None)
}

#[cfg(target_os = "macos")]
pub(super) fn review_install_override(path: Option<&Path>) -> io::Result<Option<ReviewedImage>> {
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

const IMAGE_METADATA_LEN: usize = 128;
const MAGIC: &[u8; 8] = b"ZYNKELF1";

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

    use object::read::{elf::ElfFile64, ReadCache};
    use object::{
        elf, Architecture, Object, ObjectKind, ObjectSection, ObjectSegment, SegmentFlags,
    };

    use super::{ReviewedImage, IMAGE_METADATA_LEN, MAGIC};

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

    pub(in crate::remote) fn open_reviewed_linux_image(
        path: &Path,
        expected_sha: &str,
    ) -> io::Result<ReviewedImage> {
        // O_NONBLOCK ensures a supplied FIFO cannot hang before the fstat check.
        let source = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)?;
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
        let build_sha = inspect_elf(&bytes, expected_sha)?;
        bytes.rewind()?;
        Ok(ReviewedImage {
            bytes,
            sha256,
            build_sha,
        })
    }

    fn inspect_elf(bytes: &File, expected_sha: &str) -> io::Result<String> {
        let cache = ReadCache::new(bytes);
        let elf = ElfFile64::<object::LittleEndian, _>::parse(&cache)
            .map_err(|error| invalid(format!("not an ELF64 little-endian file: {error}")))?;
        if elf.architecture() != Architecture::X86_64
            || !matches!(elf.kind(), ObjectKind::Executable | ObjectKind::Dynamic)
            || elf.entry() == 0
            || !matches!(
                elf.elf_header().e_ident.os_abi,
                elf::ELFOSABI_NONE | elf::ELFOSABI_GNU
            )
            || !elf.segments().any(|segment| {
                let (_, file_size) = segment.file_range();
                matches!(segment.flags(), SegmentFlags::Elf { p_type: elf::PT_LOAD, p_flags }
                    if p_flags.0 & elf::PF_X.0 != 0)
                    && elf
                        .entry()
                        .checked_sub(segment.address())
                        .is_some_and(|offset| offset < file_size)
            })
        {
            return Err(invalid("not a Linux x86-64 executable"));
        }
        let mut records = elf
            .sections()
            .filter(|section| section.name_bytes().ok() == Some(b".zynk.image"));
        let section = records
            .next()
            .ok_or_else(|| invalid("missing build metadata"))?;
        if records.next().is_some() || section.size() != IMAGE_METADATA_LEN as u64 {
            return Err(invalid("ambiguous or oversized build metadata"));
        }
        let record = section.data().map_err(|error| invalid(error.to_string()))?;
        validate_image_metadata(record, expected_sha)
    }

    fn validate_image_metadata(record: &[u8], expected_sha: &str) -> io::Result<String> {
        fn field(field: &[u8]) -> io::Result<&str> {
            let len = field
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(field.len());
            if field[len..].iter().any(|&byte| byte != 0) {
                return Err(invalid("nonzero padding in metadata"));
            }
            std::str::from_utf8(&field[..len]).map_err(|_| invalid("non-UTF-8 build metadata"))
        }

        if record.len() != IMAGE_METADATA_LEN
            || &record[..8] != MAGIC
            || record[12..16].iter().any(|&byte| byte != 0)
            || record[112..].iter().any(|&byte| byte != 0)
        {
            return Err(invalid("unrecognized metadata format"));
        }
        let protocol = u32::from_le_bytes(record[8..12].try_into().expect("four bytes"));
        if protocol != crate::protocol::PROTOCOL_VERSION
            || field(&record[16..48])? != crate::build_info::BASE_VERSION
        {
            return Err(invalid("version or protocol doesn't match this client"));
        }
        let sha = field(&record[48..112])?;
        if let Some(problem) = crate::build_sha::attested_sha_problem(sha) {
            return Err(invalid(format!(
                "Linux source cannot be attested: {problem}"
            )));
        }
        if sha != expected_sha {
            return Err(invalid(format!(
                "Linux source {sha} doesn't match this client ({expected_sha})"
            )));
        }
        Ok(sha.to_owned())
    }

    #[cfg(test)]
    mod tests {
        use std::io::Write as _;

        use super::*;
        use crate::remote::linux_artifact::encode_image_metadata;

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
    }
}

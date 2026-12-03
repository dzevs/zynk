//! Bounded, non-executing ELF metadata reader shared by Darwin custody and Linux audits.

use std::{fs::File, io};

use object::elf;
use object::read::{
    elf::{FileHeader as _, ProgramHeader as _, SectionHeader as _},
    ReadCache,
};

#[path = "linux_image_record.rs"]
mod record;
use record::{IMAGE_METADATA_LEN, MAGIC};

const MAX_PROGRAM_HEADERS: u16 = 128;
const MAX_SECTION_HEADERS: u16 = 1024;
const MAX_SECTION_NAMES_BYTES: u64 = 64 * 1024;
const NAME: &[u8] = b".zynk.image\0";

#[derive(Debug)]
pub struct ImageMetadata {
    pub version: String,
    pub build_sha: String,
    pub protocol: u32,
}

fn invalid(message: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("Linux remote image custody (ADR 0013): {message}"),
    )
}

pub fn inspect_elf(file: &File) -> io::Result<ImageMetadata> {
    let file_len = file.metadata()?.len();
    let data = ReadCache::new(file);
    let header = elf::FileHeader64::<object::LittleEndian>::parse(&data)
        .map_err(|_| invalid("not an ELF64 image"))?;
    let endian = header.endian().map_err(invalid)?;
    if header.e_machine(endian) != elf::EM_X86_64
        || !matches!(header.e_type(endian), elf::ET_EXEC | elf::ET_DYN)
        || !matches!(
            header.e_ident().os_abi,
            elf::ELFOSABI_NONE | elf::ELFOSABI_GNU
        )
    {
        return Err(invalid("expected a Linux x86-64 executable"));
    }
    let phnum = header.e_phnum(endian);
    let shnum = header.e_shnum(endian);
    let names_index = header.e_shstrndx(endian).0;
    // Reject extended counts and indexes before asking object to read either table.
    if !(1..=MAX_PROGRAM_HEADERS).contains(&phnum)
        || !(1..=MAX_SECTION_HEADERS).contains(&shnum)
        || !(1..shnum).contains(&names_index)
    {
        return Err(invalid(
            "unsupported ELF header count or section-name index",
        ));
    }
    let entry = header.e_entry(endian);
    if entry == 0
        || !header
            .program_headers(endian, &data)
            .map_err(invalid)?
            .iter()
            .any(|segment| {
                let size = segment.p_filesz(endian);
                segment.p_type(endian) == elf::PT_LOAD
                    && segment.p_flags(endian).contains(elf::PF_X)
                    && size <= segment.p_memsz(endian)
                    && segment
                        .p_offset(endian)
                        .checked_add(size)
                        .is_some_and(|end| end <= file_len)
                    && entry
                        .checked_sub(segment.p_vaddr(endian))
                        .is_some_and(|offset| offset < size)
            })
    {
        return Err(invalid("no executable load segment contains the ELF entry"));
    }
    let sections = header.section_headers(endian, &data).map_err(invalid)?;
    let names = sections
        .get(usize::from(names_index))
        .ok_or_else(|| invalid("missing ELF section-name table"))?;
    if names.sh_type(endian) != elf::SHT_STRTAB
        || !(1..=MAX_SECTION_NAMES_BYTES).contains(&names.sh_size(endian))
    {
        return Err(invalid("invalid or oversized ELF section-name table"));
    }
    let names = names.data(endian, &data).map_err(invalid)?;
    let mut image = None;
    for section in sections.iter() {
        let offset = section.sh_name(endian) as usize;
        if offset >= names.len() {
            return Err(invalid("section name is outside the ELF name table"));
        }
        // Compare only the exact name and its terminator rather than searching for each NUL.
        if !names[offset..].starts_with(NAME) {
            continue;
        }
        if image.is_some() {
            return Err(invalid("duplicate .zynk.image section"));
        }
        if section.sh_type(endian) != elf::SHT_PROGBITS
            || section.sh_size(endian) != IMAGE_METADATA_LEN as u64
        {
            return Err(invalid("invalid .zynk.image section type or size"));
        }
        image = Some(section.data(endian, &data).map_err(invalid)?);
    }
    decode(image.ok_or_else(|| invalid("missing .zynk.image section"))?)
}

fn decode(record: &[u8]) -> io::Result<ImageMetadata> {
    if record.len() != IMAGE_METADATA_LEN
        || !record.starts_with(MAGIC)
        || record[12..16]
            .iter()
            .chain(&record[112..])
            .any(|byte| *byte != 0)
    {
        return Err(invalid("invalid .zynk.image record"));
    }
    fn field(bytes: &[u8]) -> io::Result<String> {
        let len = bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(bytes.len());
        if bytes[len..].iter().any(|byte| *byte != 0) {
            return Err(invalid("nonzero .zynk.image field padding"));
        }
        String::from_utf8(bytes[..len].to_vec()).map_err(invalid)
    }
    Ok(ImageMetadata {
        protocol: u32::from_le_bytes(record[8..12].try_into().map_err(invalid)?),
        version: field(&record[16..48])?,
        build_sha: field(&record[48..112])?,
    })
}

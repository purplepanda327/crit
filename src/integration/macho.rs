use super::{GC_MARKERS_NAME, contains};
use object::{
    Architecture, Endianness, FileKind,
    macho::{self, MachHeader64},
    read::macho::{FatArch, MachHeader, MachOFatFile32, MachOFatFile64, Section, Segment},
};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::FileExt,
};

// Load commands and fat-architecture records live at the start of each image.
// Larger or unusual thin headers retain the ordinary streaming search.
const HEADER_BYTES: u64 = 16 * 1024;

fn prefix(file: &File, offset: u64, size: u64) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; size.min(HEADER_BYTES) as usize];
    file.read_exact_at(&mut bytes, offset)?;
    Ok(bytes)
}

fn cstrings(header: &[u8]) -> Option<(u64, u64)> {
    let mach = MachHeader64::<Endianness>::parse(header, 0).ok()?;
    let endian = mach.endian().ok()?;
    let mut commands = mach.load_commands(endian, header, 0).ok()?;
    while let Some(command) = commands.next().ok()? {
        let Some((segment, sections)) = command.segment_64().ok()? else {
            continue;
        };
        if segment.name() == b"__TEXT" {
            let sections = segment.sections(endian, sections).ok()?;
            for record in segment.section_offsets(endian, sections) {
                let (section, offset) = record.ok()?;
                if section.name() == b"__cstring" {
                    return section.file_range(endian, offset);
                }
            }
        }
    }
    None
}

fn scan_image(file: &mut File, start: u64, size: u64, header: &[u8]) -> io::Result<bool> {
    if let Some((offset, length)) = cstrings(header)
        && offset.checked_add(length).is_some_and(|end| end <= size)
    {
        file.seek(SeekFrom::Start(start + offset))?;
        // The first string has a boundary even when the preceding section ends in a non-NUL.
        if contains(
            [0].as_slice().chain((&mut *file).take(length)),
            GC_MARKERS_NAME,
        )? {
            return Ok(true);
        }
    }
    // Wrappers and Bun versions with a different option-table layout keep their old lookup.
    file.seek(SeekFrom::Start(start))?;
    contains(file.take(size), GC_MARKERS_NAME)
}

pub(super) fn contains_marker(file: &mut File, size: u64) -> io::Result<bool> {
    let header = prefix(file, 0, size)?;
    match FileKind::parse(header.as_slice()) {
        Ok(FileKind::MachOFat32) => match MachOFatFile32::parse(header.as_slice()) {
            Ok(fat) => scan_arches(file, size, fat.arches()),
            Err(_) => Ok(false),
        },
        Ok(FileKind::MachOFat64) => match MachOFatFile64::parse(header.as_slice()) {
            Ok(fat) => scan_arches(file, size, fat.arches()),
            Err(_) => Ok(false),
        },
        _ => scan_image(file, 0, size, &header),
    }
}

fn scan_arches(file: &mut File, file_size: u64, arches: &[impl FatArch]) -> io::Result<bool> {
    // Prefer the spawning architecture, including x86_64 under Rosetta. If the file
    // only has a specialized subtype for this CPU, the kernel may choose another
    // architecture. Require the option in every candidate in that case.
    let (native, generic) = if cfg!(target_arch = "aarch64") {
        (Architecture::Aarch64, macho::CPU_SUBTYPE_ARM64_ALL)
    } else {
        (Architecture::X86_64, macho::CPU_SUBTYPE_X86_64_ALL)
    };
    let native_available = arches
        .iter()
        .any(|arch| arch.architecture() == native && arch.cpusubtype().id() == generic);
    let mut matched = false;
    for arch in arches.iter().filter(|arch| {
        matches!(
            arch.architecture(),
            Architecture::X86_64 | Architecture::Aarch64
        ) && (!native_available || arch.architecture() == native)
    }) {
        let (start, size) = arch.file_range();
        if size == 0 || start.checked_add(size).is_none_or(|end| end > file_size) {
            return Ok(false);
        }
        let header = prefix(file, start, size)?;
        let Ok(mach) = MachHeader64::<Endianness>::parse(header.as_slice(), 0) else {
            return Ok(false);
        };
        if !mach.endian().is_ok_and(|endian| {
            mach.cputype(endian) == arch.cputype()
                && mach.cpusubtype(endian).id() == arch.cpusubtype().id()
        }) || !scan_image(file, start, size, &header)?
        {
            return Ok(false);
        }
        matched = true;
    }
    Ok(matched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use object::{
        BigEndian, LittleEndian,
        macho::{CpuType, FatArch32, FatArch64, FatHeader, Section64, SegmentCommand64},
        pod::from_bytes_mut,
    };
    use std::io::Write;

    const STRINGS: usize = 768;

    fn subtype(cpu: CpuType) -> macho::CpuSubtype {
        macho::CpuSubtype(0).with_id(if cpu == macho::CPU_TYPE_ARM64 {
            macho::CPU_SUBTYPE_ARM64_ALL
        } else {
            macho::CPU_SUBTYPE_X86_64_ALL
        })
    }

    fn image(cpu: CpuType) -> Vec<u8> {
        let mut bytes = vec![0; 1024];
        let (header, rest) = from_bytes_mut::<MachHeader64<LittleEndian>>(&mut bytes).unwrap();
        header.magic.set(BigEndian, macho::MH_CIGAM_64);
        header.cputype.set(LittleEndian, cpu);
        header.cpusubtype.set(LittleEndian, subtype(cpu));
        header.filetype.set(LittleEndian, macho::MH_EXECUTE);
        header.ncmds.set(LittleEndian, 1);
        let size = (size_of::<SegmentCommand64<LittleEndian>>()
            + size_of::<Section64<LittleEndian>>()) as u32;
        header.sizeofcmds.set(LittleEndian, size);
        let (segment, rest) = from_bytes_mut::<SegmentCommand64<LittleEndian>>(rest).unwrap();
        segment.cmd.set(LittleEndian, macho::LC_SEGMENT_64);
        segment.cmdsize.set(LittleEndian, size);
        segment.nsects.set(LittleEndian, 1);
        segment.segname[..6].copy_from_slice(b"__TEXT");
        let (section, _) = from_bytes_mut::<Section64<LittleEndian>>(rest).unwrap();
        section.sectname[..9].copy_from_slice(b"__cstring");
        section.offset.set(LittleEndian, STRINGS as u32);
        section.size.set(LittleEndian, 128);
        bytes
    }

    fn lookup(bytes: &[u8]) -> bool {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        contains_marker(&mut file, bytes.len() as u64).unwrap()
    }

    #[test]
    fn thin_images_prefer_cstrings_and_keep_unusual_option_tables() {
        let mut thin = image(macho::CPU_TYPE_ARM64);
        assert_eq!(cstrings(&thin), Some((STRINGS as u64, 128)));
        assert!(!lookup(&thin));
        thin[STRINGS - 1] = b'x';
        thin[STRINGS..STRINGS + GC_MARKERS_NAME.len() - 1].copy_from_slice(&GC_MARKERS_NAME[1..]);
        assert!(lookup(&thin));
        let mut other = image(macho::CPU_TYPE_ARM64);
        other[400..400 + GC_MARKERS_NAME.len()].copy_from_slice(GC_MARKERS_NAME);
        assert!(lookup(&other));
        other[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            lookup(&other),
            "invalid load commands use the bounded streaming scan"
        );
    }

    #[test]
    fn universal_images_only_accept_options_supported_by_the_launched_architecture() {
        let native = if cfg!(target_arch = "aarch64") {
            macho::CPU_TYPE_ARM64
        } else {
            macho::CPU_TYPE_X86_64
        };
        let other = if native == macho::CPU_TYPE_ARM64 {
            macho::CPU_TYPE_X86_64
        } else {
            macho::CPU_TYPE_ARM64
        };
        let mut fat = vec![0; 4096];
        let (header, mut entries) = from_bytes_mut::<FatHeader>(&mut fat).unwrap();
        header.magic.set(BigEndian, macho::FAT_MAGIC);
        header.nfat_arch.set(BigEndian, 2);
        for (cpu, offset) in [(other, 1024), (native, 2048)] {
            let (entry, next) = from_bytes_mut::<FatArch32>(entries).unwrap();
            entry.cputype.set(BigEndian, cpu);
            entry.cpusubtype.set(BigEndian, subtype(cpu));
            entry.offset.set(BigEndian, offset);
            entry.size.set(BigEndian, 1024);
            entries = next;
        }
        fat[1024..2048].copy_from_slice(&image(other));
        fat[2048..3072].copy_from_slice(&image(native));
        fat[1024 + STRINGS..1024 + STRINGS + GC_MARKERS_NAME.len()]
            .copy_from_slice(GC_MARKERS_NAME);
        assert!(!lookup(&fat));
        fat[2048 + STRINGS..2048 + STRINGS + GC_MARKERS_NAME.len()]
            .copy_from_slice(GC_MARKERS_NAME);
        assert!(lookup(&fat));
        fat[1024 + STRINGS..1024 + STRINGS + GC_MARKERS_NAME.len()].fill(0);
        assert!(
            lookup(&fat),
            "only the native slice needs to support the option"
        );
        assert!(
            !lookup(&fat[..2000]),
            "the selected slice must be contained in the file"
        );
        let (header, entries) = from_bytes_mut::<FatHeader>(&mut fat).unwrap();
        header.magic.set(BigEndian, macho::FAT_MAGIC_64);
        header.nfat_arch.set(BigEndian, 1);
        let (entry, _) = from_bytes_mut::<FatArch64>(entries).unwrap();
        entry.cputype.set(BigEndian, native);
        entry.cpusubtype.set(BigEndian, subtype(native));
        entry.offset.set(BigEndian, 2048);
        entry.size.set(BigEndian, 1024);
        assert!(lookup(&fat));
    }
}

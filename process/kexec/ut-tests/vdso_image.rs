// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! vDSO image tests: ELF layout, symbol resolution and (on supported arches)
//! mapping into an empty user address space.

use unittest::{assert, assert_eq, def_test};

use super::*;

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}

/// Finds the PT_DYNAMIC program-header offset in the image.
fn dynamic_off(img: &[u8]) -> usize {
    let phoff = u64_at(img, 32) as usize;
    let phnum = u16_at(img, 56) as usize;
    for i in 0..phnum {
        let o = phoff + i * PHDR_BYTES;
        if u32_at(img, o) == PT_DYNAMIC {
            return u64_at(img, o + 8) as usize;
        }
    }
    panic!("no PT_DYNAMIC");
}

/// Reads a `DT_*` value from the dynamic section.
fn dyn_val(img: &[u8], tag: u64) -> Option<u64> {
    let mut o = dynamic_off(img);
    loop {
        let t = u64_at(img, o);
        let v = u64_at(img, o + 8);
        if t == DT_NULL {
            return None;
        }
        if t == tag {
            return Some(v);
        }
        o += 16;
    }
}

/// Resolves a symbol name through the SysV `DT_HASH` table, returning its
/// `Elf64_Sym` offset.
fn lookup(img: &[u8], name: &str) -> Option<usize> {
    let hash = dyn_val(img, DT_HASH)? as usize;
    let symtab = dyn_val(img, DT_SYMTAB)? as usize;
    let strtab = dyn_val(img, DT_STRTAB)? as usize;
    let nbucket = u32_at(img, hash) as usize;
    let bucket = u32_at(
        img,
        hash + 8 + (elf_hash(name.as_bytes()) as usize % nbucket) * 4,
    ) as usize;
    let mut idx = bucket;
    while idx != 0 {
        let sym = symtab + idx * SYM_BYTES;
        let name_off = u32_at(img, sym) as usize;
        let end = img[strtab + name_off..]
            .iter()
            .position(|&b| b == 0)
            .unwrap();
        if &img[strtab + name_off..strtab + name_off + end] == name.as_bytes() {
            return Some(sym);
        }
        let nchain = u32_at(img, hash + 4) as usize;
        let chain = hash + 8 + nbucket * 4;
        idx = u32_at(img, chain + idx * 4) as usize;
        if idx >= nchain {
            return None;
        }
    }
    None
}

#[def_test]
fn header_is_a_dyn_elf() {
    let img = image();
    if !has_builtin() {
        assert!(img.is_empty());
        return unittest::TestResult::Ok;
    }
    assert_eq!(&img[0..4], &[0x7F, b'E', b'L', b'F']);
    assert_eq!(img[4], 2); // ELFCLASS64
    assert_eq!(img[5], 1); // little-endian
    assert_eq!(u16_at(&img, 16), ET_DYN);
    assert_eq!(u64_at(&img, 32), ELF_HEADER_BYTES as u64);
    assert_eq!(u16_at(&img, 56), 2); // two program headers
    #[cfg(target_arch = "aarch64")]
    assert_eq!(u16_at(&img, 18), EM_AARCH64);
    #[cfg(target_arch = "x86_64")]
    assert_eq!(u16_at(&img, 18), EM_X86_64);
}

#[def_test]
fn load_segment_covers_image_read_execute() {
    let img = image();
    if !has_builtin() {
        return unittest::TestResult::Ok;
    }
    let phoff = u64_at(&img, 32) as usize;
    assert_eq!(u32_at(&img, phoff), PT_LOAD);
    assert_eq!(u32_at(&img, phoff + 4), PF_R | PF_X);
    assert_eq!(u64_at(&img, phoff + 32), img.len() as u64);
    assert_eq!(u64_at(&img, phoff + 40), img.len() as u64);
    assert_eq!(u64_at(&img, phoff + 48), PAGE_SIZE_4K as u64);
}

#[def_test]
fn time_symbols_resolve_to_syscall_trampolines() {
    let img = image();
    if !has_builtin() {
        return unittest::TestResult::Ok;
    }
    for name in ["clock_gettime", "gettimeofday"] {
        let sym = lookup(&img, name).unwrap_or_else(|| panic!("missing {name}"));
        let value = u64_at(&img, sym + 8) as usize;
        let size = u64_at(&img, sym + 16) as usize;
        assert!(size > 0);
        assert!(value + size <= img.len());
        // The code must be a non-empty trampoline inside the image.
        assert!(img[value..value + size].iter().any(|&b| b != 0));
    }
    #[cfg(target_arch = "x86_64")]
    assert!(lookup(&img, "time").is_some());
}

#[def_test]
fn aarch64_trampoline_encodes_svc() {
    #[cfg(target_arch = "aarch64")]
    {
        let code = aarch64_trampoline(113);
        assert_eq!(code.len(), 12);
        // movz x8, #113
        assert_eq!(u32_at(&code, 0), 0xD280_0000 | (113 << 5) | 8);
        assert_eq!(u32_at(&code, 4), 0xD400_0001); // svc #0
        assert_eq!(u32_at(&code, 8), 0xD65F_03C0); // ret
    }
}

#[def_test]
fn x86_64_trampoline_encodes_syscall() {
    #[cfg(target_arch = "x86_64")]
    {
        let code = x86_64_trampoline(228);
        assert_eq!(code[0], 0xB8);
        assert_eq!(u32_at(&code, 1), 228);
        assert_eq!(&code[5..7], &[0x0F, 0x05]);
        assert_eq!(code[7], 0xC3);
    }
}

#[def_test]
fn vaddr_is_a_fixed_page_above_the_trampoline() {
    assert!(VDSO_VADDR.is_multiple_of(PAGE_SIZE_4K));
    assert_eq!(VDSO_VADDR, kaddr_layout::SIGNAL_TRAMPOLINE + PAGE_SIZE_4K);
    assert!(
        VDSO_VADDR + PAGE_SIZE_4K <= kaddr_layout::USER_STACK_TOP - kaddr_layout::USER_STACK_SIZE
    );
}

#[def_test]
fn image_fits_one_page() {
    let img = image();
    if !has_builtin() {
        return unittest::TestResult::Ok;
    }
    assert!(img.len() <= PAGE_SIZE_4K);
}

#[def_test]
fn map_builtin_installs_read_execute_vdso() {
    if !has_builtin() {
        return unittest::TestResult::Ok;
    }
    let mut mm = memspace::MmSpace::new_user_empty().unwrap();
    crate::vdso::map_builtin(&mut mm).unwrap();
    let vma = mm.find_vma(memaddr::VirtAddr::from(VDSO_VADDR)).unwrap();
    assert!(
        vma.flags()
            .contains(khal::paging::MappingFlags::USER | khal::paging::MappingFlags::EXECUTE)
    );
    let mut magic = [0u8; 4];
    mm.read(memaddr::VirtAddr::from(VDSO_VADDR), &mut magic)
        .unwrap();
    assert_eq!(&magic, &[0x7F, b'E', b'L', b'F']);
}

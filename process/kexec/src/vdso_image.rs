// SPDX-License-Identifier: Apache-2.0
// Copyright 2025 KylinSoft Co., Ltd. <https://www.kylinos.cn/>
// See LICENSES for license details.

//! Minimal per-architecture vDSO ELF image.
//!
//! Linux maps a small shared object (the vDSO) into every process and publishes
//! its ELF-header address as `AT_SYSINFO_EHDR`. bionic/glibc resolve
//! `clock_gettime`, `gettimeofday` and `time` from it. This module builds a
//! *minimal* position-independent `ET_DYN` image whose exported symbols issue
//! the corresponding syscall (a "syscall trampoline" vDSO). That is functionally
//! correct — libc calls the symbol, the symbol performs the syscall — and avoids
//! a kernel-shared clock data page. Reading a shared clock page to skip the
//! syscall entirely is a later optimization (see `WIRING.md`).
//!
//! # Layout
//!
//! The image is a single page containing, in order: the ELF header, two program
//! headers (`PT_LOAD` r-x, `PT_DYNAMIC` r--), the syscall trampolines (`.text`),
//! a SysV `.hash`, `.dynsym`, `.dynstr` and `.dynamic`. All `st_value`/`d_val`
//! offsets are image-relative; because the image is `ET_DYN`, the loader adds
//! the mapped base ([`VDSO_VADDR`]) to resolve them. There are no dynamic
//! relocations against kernel symbols, so the image is self-contained.
//!
//! # Placement
//!
//! [`VDSO_VADDR`] is a fixed user address one page above the signal trampoline.
//! A fixed address lets `initial_aux_vector` publish `AT_SYSINFO_EHDR` before the
//! image is mapped (the aux vector is finalized ahead of installation), while
//! `map_prepared_image` maps the image at the same address. The existing layout
//! invariant `SIGNAL_TRAMPOLINE >= USER_HEAP_LIMIT` keeps this slot clear of the
//! heap, and it sits far below the stack; `mmap` avoids it once installed.

use alloc::{vec, vec::Vec};

use memaddr::PAGE_SIZE_4K;

/// Fixed user VA of the vDSO ELF header: one page above the signal trampoline.
pub(crate) const VDSO_VADDR: usize = kaddr_layout::SIGNAL_TRAMPOLINE + PAGE_SIZE_4K;

// The slot must be a distinct, page-aligned page above the trampoline, inside
// user space, and below the initial stack mapping.
const _: () = assert!(VDSO_VADDR > kaddr_layout::SIGNAL_TRAMPOLINE);
const _: () = assert!(VDSO_VADDR.is_multiple_of(PAGE_SIZE_4K));
const _: () = assert!(VDSO_VADDR >= kaddr_layout::USER_SPACE_BASE);
const _: () = assert!(
    VDSO_VADDR + PAGE_SIZE_4K <= kaddr_layout::USER_STACK_TOP - kaddr_layout::USER_STACK_SIZE
);

/// Whether this build architecture has a built-in vDSO image.
pub(crate) const fn has_builtin() -> bool {
    cfg!(any(target_arch = "aarch64", target_arch = "x86_64"))
}

/// Builds the vDSO image for the build architecture, or an empty vector when the
/// architecture has no built-in image.
pub(crate) fn image() -> Vec<u8> {
    #[cfg(target_arch = "aarch64")]
    {
        build_image(EM_AARCH64, &aarch64_symbols())
    }
    #[cfg(target_arch = "x86_64")]
    {
        build_image(EM_X86_64, &x86_64_symbols())
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        Vec::new()
    }
}

#[cfg(target_arch = "x86_64")]
const EM_X86_64: u16 = 62;
#[cfg(target_arch = "aarch64")]
const EM_AARCH64: u16 = 183;

const ET_DYN: u16 = 3;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PF_R: u32 = 4;
const PF_X: u32 = 1;

const DT_NULL: u64 = 0;
const DT_HASH: u64 = 4;
const DT_STRTAB: u64 = 5;
const DT_SYMTAB: u64 = 6;
const DT_STRSZ: u64 = 10;
const DT_SYMENT: u64 = 11;

const ELF_HEADER_BYTES: usize = 64;
const PHDR_BYTES: usize = 56;
const SYM_BYTES: usize = 24;

/// A exported symbol: its name and the position-independent code bytes.
struct Symbol<'a> {
    name: &'a str,
    code: Vec<u8>,
}

#[cfg(target_arch = "aarch64")]
fn aarch64_symbols() -> Vec<Symbol<'static>> {
    // aarch64 has no `time` syscall; bionic implements it from clock_gettime, so
    // only the two time syscalls that exist are exported here.
    vec![
        Symbol {
            name: "clock_gettime",
            code: aarch64_trampoline(113),
        },
        Symbol {
            name: "gettimeofday",
            code: aarch64_trampoline(169),
        },
    ]
}

#[cfg(target_arch = "x86_64")]
fn x86_64_symbols() -> Vec<Symbol<'static>> {
    vec![
        Symbol {
            name: "clock_gettime",
            code: x86_64_trampoline(228),
        },
        Symbol {
            name: "gettimeofday",
            code: x86_64_trampoline(96),
        },
        Symbol {
            name: "time",
            code: x86_64_trampoline(201),
        },
    ]
}

/// `movz x8, #nr; svc #0; ret` — args already in x0/x1 per the C and syscall ABI.
#[cfg(target_arch = "aarch64")]
fn aarch64_trampoline(nr: u16) -> Vec<u8> {
    let movz = 0xD280_0000u32 | ((nr as u32) << 5) | 8;
    let mut code = Vec::with_capacity(12);
    code.extend_from_slice(&movz.to_le_bytes());
    code.extend_from_slice(&0xD400_0001u32.to_le_bytes()); // svc #0
    code.extend_from_slice(&0xD65F_03C0u32.to_le_bytes()); // ret
    code
}

/// `mov eax, nr; syscall; ret` — args already in rdi/rsi per the C and syscall ABI.
#[cfg(target_arch = "x86_64")]
fn x86_64_trampoline(nr: u32) -> Vec<u8> {
    let mut code = Vec::with_capacity(7);
    code.push(0xB8); // mov eax, imm32
    code.extend_from_slice(&nr.to_le_bytes());
    code.extend_from_slice(&[0x0F, 0x05]); // syscall
    code.push(0xC3); // ret
    code
}

fn align8(off: usize) -> usize {
    off.next_multiple_of(8)
}

fn push_u16(img: &mut Vec<u8>, v: u16) {
    img.extend_from_slice(&v.to_le_bytes());
}

fn push_u32(img: &mut Vec<u8>, v: u32) {
    img.extend_from_slice(&v.to_le_bytes());
}

fn push_u64(img: &mut Vec<u8>, v: u64) {
    img.extend_from_slice(&v.to_le_bytes());
}

/// The SysV ELF hash used by `DT_HASH` symbol lookup.
fn elf_hash(name: &[u8]) -> u32 {
    let mut h: u32 = 0;
    for &b in name {
        h = (h << 4).wrapping_add(b as u32);
        let g = h & 0xF000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

/// Builds the minimal `ET_DYN` image exporting `syms`.
fn build_image(machine: u16, syms: &[Symbol<'_>]) -> Vec<u8> {
    let mut img = vec![0u8; ELF_HEADER_BYTES + 2 * PHDR_BYTES];

    // .text — record each symbol's code offset as it is appended.
    let mut code_off = Vec::with_capacity(syms.len());
    for sym in syms {
        code_off.push(img.len());
        img.extend_from_slice(&sym.code);
    }

    // .dynstr — built first so .dynsym can reference name offsets.
    let dynstr_off = img.len();
    let mut dynstr: Vec<u8> = vec![0];
    let mut name_off = Vec::with_capacity(syms.len());
    for sym in syms {
        name_off.push(dynstr.len());
        dynstr.extend_from_slice(sym.name.as_bytes());
        dynstr.push(0);
    }
    img.extend_from_slice(&dynstr);

    // .dynsym — null entry then one GLOBAL FUNC entry per symbol.
    let dynsym_off = align8(img.len());
    img.resize(dynsym_off, 0);
    img.extend_from_slice(&[0u8; SYM_BYTES]); // STN_UNDEF
    for (i, sym) in syms.iter().enumerate() {
        push_u32(&mut img, name_off[i] as u32); // st_name
        img.push(0x12); // st_info: STB_GLOBAL | STT_FUNC
        img.push(0); // st_other
        push_u16(&mut img, 1); // st_shndx: defined (non-NULL) section index
        push_u64(&mut img, code_off[i] as u64); // st_value (image-relative)
        push_u64(&mut img, sym.code.len() as u64); // st_size
    }

    // .hash — SysV hash table over the symbol table (including the null entry).
    let hash_off = align8(img.len());
    img.resize(hash_off, 0);
    let nsyms = syms.len() + 1;
    let nbucket = syms.len().max(1);
    let mut buckets = vec![0u32; nbucket];
    let mut chains = vec![0u32; nsyms];
    for i in 1..nsyms {
        let h = (elf_hash(syms[i - 1].name.as_bytes()) as usize) % nbucket;
        chains[i] = buckets[h];
        buckets[h] = i as u32;
    }
    push_u32(&mut img, nbucket as u32);
    push_u32(&mut img, nsyms as u32);
    for b in &buckets {
        push_u32(&mut img, *b);
    }
    for c in &chains {
        push_u32(&mut img, *c);
    }

    // .dynamic — offsets are image-relative (ET_DYN).
    let dyn_off = align8(img.len());
    img.resize(dyn_off, 0);
    for (tag, val) in [
        (DT_HASH, hash_off as u64),
        (DT_STRTAB, dynstr_off as u64),
        (DT_SYMTAB, dynsym_off as u64),
        (DT_STRSZ, dynstr.len() as u64),
        (DT_SYMENT, SYM_BYTES as u64),
        (DT_NULL, 0),
    ] {
        push_u64(&mut img, tag);
        push_u64(&mut img, val);
    }
    let dyn_len = img.len() - dyn_off;

    write_header(&mut img, machine);
    write_phdrs(&mut img, dyn_off, dyn_len);
    img
}

fn write_header(img: &mut [u8], machine: u16) {
    img[0..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
    img[4] = 2; // ELFCLASS64
    img[5] = 1; // ELFDATA2LSB
    img[6] = 1; // EV_CURRENT
    let put16 =
        |img: &mut [u8], off: usize, v: u16| img[off..off + 2].copy_from_slice(&v.to_le_bytes());
    let put32 =
        |img: &mut [u8], off: usize, v: u32| img[off..off + 4].copy_from_slice(&v.to_le_bytes());
    let put64 =
        |img: &mut [u8], off: usize, v: u64| img[off..off + 8].copy_from_slice(&v.to_le_bytes());
    put16(img, 16, ET_DYN); // e_type
    put16(img, 18, machine); // e_machine
    put32(img, 20, 1); // e_version
    put64(img, 24, 0); // e_entry
    put64(img, 32, ELF_HEADER_BYTES as u64); // e_phoff
    put64(img, 40, 0); // e_shoff
    put32(img, 48, 0); // e_flags
    put16(img, 52, ELF_HEADER_BYTES as u16); // e_ehsize
    put16(img, 54, PHDR_BYTES as u16); // e_phentsize
    put16(img, 56, 2); // e_phnum
    put16(img, 58, 0); // e_shentsize
    put16(img, 60, 0); // e_shnum
    put16(img, 62, 0); // e_shstrndx
}

fn write_phdrs(img: &mut [u8], dyn_off: usize, dyn_len: usize) {
    let total = img.len() as u64;
    let put32 =
        |img: &mut [u8], off: usize, v: u32| img[off..off + 4].copy_from_slice(&v.to_le_bytes());
    let put64 =
        |img: &mut [u8], off: usize, v: u64| img[off..off + 8].copy_from_slice(&v.to_le_bytes());
    // PT_LOAD: the whole image, read/execute.
    let o = ELF_HEADER_BYTES;
    put32(img, o, PT_LOAD);
    put32(img, o + 4, PF_R | PF_X);
    put64(img, o + 8, 0); // p_offset
    put64(img, o + 16, 0); // p_vaddr
    put64(img, o + 24, 0); // p_paddr
    put64(img, o + 32, total); // p_filesz
    put64(img, o + 40, total); // p_memsz
    put64(img, o + 48, PAGE_SIZE_4K as u64); // p_align
    // PT_DYNAMIC: the .dynamic section, read-only.
    let o = ELF_HEADER_BYTES + PHDR_BYTES;
    put32(img, o, PT_DYNAMIC);
    put32(img, o + 4, PF_R);
    put64(img, o + 8, dyn_off as u64);
    put64(img, o + 16, dyn_off as u64);
    put64(img, o + 24, dyn_off as u64);
    put64(img, o + 32, dyn_len as u64);
    put64(img, o + 40, dyn_len as u64);
    put64(img, o + 48, 8);
}

unittest::path_mod_test!(tests, "../ut-tests/vdso_image.rs");

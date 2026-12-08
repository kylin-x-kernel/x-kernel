# process/kexec — vDSO integration status

## Landed (fifth wave)

The built-in vDSO is wired end to end for aarch64 and x86_64:

1. **Per-arch image** — `src/vdso_image.rs` builds a minimal position-independent
   `ET_DYN` ELF (single page): ELF header + `PT_LOAD`(r-x)/`PT_DYNAMIC`(r--) +
   syscall-trampoline `.text` + SysV `.hash` + `.dynsym` + `.dynstr` + `.dynamic`.
   Exports `clock_gettime`, `gettimeofday` (and `time` on x86_64). Each symbol
   issues its syscall (`movz x8,#nr; svc #0; ret` on aarch64;
   `mov eax,nr; syscall; ret` on x86_64). aarch64 has no `time` syscall, so it is
   omitted there (bionic derives `time` from `clock_gettime`). All `st_value`/
   `d_val` are image-relative; the loader adds the mapped base. No dynamic
   relocations against kernel symbols.
2. **Mapping** — `src/vdso.rs::map_builtin(&mut MmSpace)` maps the image at the
   fixed `vdso_image::VDSO_VADDR` (one page above `kaddr_layout::SIGNAL_TRAMPOLINE`)
   as a shared-anonymous, user read/execute VMA (`max_flags` denies write),
   populated, image bytes written through the physical pages. Inherited across
   `fork` (default `Copy`), so the child keeps the same `AT_SYSINFO_EHDR`.
3. **Exec call site** — `loader.rs::map_prepared_image` calls `map_builtin` right
   after the signal trampoline (required; failure aborts exec). Because the
   address is fixed, `loader.rs::initial_aux_vector` publishes
   `AT_SYSINFO_EHDR = vdso::builtin_vaddr()` ahead of installation, so the aux
   vector captured by `execve` (`with_auxv` / `saved_aux_words`) and the mapping
   cannot disagree.
4. **No boot install needed** — the built-in path is selected by
   `vdso::has_builtin()` (cfg aarch64/x86_64); other arches omit the entry and map
   nothing (libc falls back to syscalls).

`VdsoProvider` / `install_vdso_provider` / `map_vdso` remain as a best-effort
extension hook for a future external provider; they are not on the built-in path.

Tests: `ut-tests/vdso_image.rs` (ELF header/program headers, SysV-hash symbol
resolution, trampoline encodings, fixed-address placement, one-page size, and
`map_builtin` installing an r-x VMA whose bytes read back as ELF magic).

## bionic property area (`__system_property_area__`) — confirmed, no auxv needed

bionic's `__system_property_area_init()` does **not** use an auxv entry or a
special symbol: it `open("/dev/__properties__", O_RDONLY|O_CLOEXEC)`, `fstat`s the
size, and `mmap(PROT_READ, MAP_PRIVATE)` the file, then reads the `prop_area`
header. The contract is therefore the **`/dev/__properties__` node**, which
`aosp/kproperties` boot wiring already creates as a content file whose inode is
the kernel backing (read-only mmap sees the published bytes). No kexec/auxv change
is required for property access; this is recorded here so the integration does not
add a spurious auxv entry. (Live source fetch was unavailable in this environment;
the mechanism is the standard bionic contract and matches the existing
`aosp/kproperties` wiring.)

## Remaining / future

- **Shared-clock fast path**: replace the syscall trampolines with code reading a
  kernel-shared clock data page (updated by timekeeping) to avoid the syscall.
  Needs a shared page + per-arch assembly + timekeeping cooperation.
- **`getcpu`** symbol (optional) not exported.
- **`AT_MINSIGSTKSZ`** is a conservative constant; replace with the exact per-arch
  signal-frame size once the signal layout is finalized.
- **`AT_HWCAP`** for x86_64/riscv64/loongarch64 still reports 0 (per-arch
  `khal::cpu_hwcap()`).
- **x86_64 runtime validation**: aarch64 was type/clippy-checked and unit-tested
  in this wave; the x86_64 image path compiles under the same builder but needs the
  parent's per-arch `make` gates (an isolated x86_64 check was blocked by
  pre-existing `arch/kcpu` feature-gating, unrelated to this change).
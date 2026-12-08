# posix/mm — userfaultfd integration wiring needed

`src/uffd.rs` implements the `userfaultfd(2)` descriptor and the SIGBUS-mode
ioctl ABI surface (`UFFDIO_API`/`REGISTER`/`UNREGISTER`/`WAKE`/`COPY`/
`ZEROPAGE`). The address-space effects belong to `mm/memspace`, which is owned
outside this agent's edit scope. They are reached through the `UffdMmOps` hook.

## Interface (defined in `src/uffd.rs`)

```rust
pub trait UffdMmOps: Send + Sync {
    fn register(&self, ctx: &Arc<UffdCtx>, start: usize, len: usize) -> KResult<()>;
    fn unregister(&self, ctx: &Arc<UffdCtx>, start: usize, len: usize) -> KResult<()>;
    fn fill(&self, ctx: &Arc<UffdCtx>, dst: usize, len: usize, src: Option<usize>)
        -> KResult<(usize, Option<KError>)>;
}
pub fn install_mm_ops(ops: Arc<dyn UffdMmOps>);
```

Until `install_mm_ops` is called, `REGISTER`/`COPY`/`ZEROPAGE` return `ENOSYS`;
`API` and `WAKE` work standalone.

## What the integration must implement (in `mm/memspace`)

1. **Range registration.** `register` records `[start, start+len)` against the
   current address space, associated with `ctx` (the `UffdCtx.open` flag lets a
   fault check the descriptor is still live). `unregister` drops it. The range
   must be a private anonymous VMA (ART registers the emptied
   `MREMAP_DONTUNMAP` source).
2. **Missing-page fault → SIGBUS.** The page-fault path must check whether the
   faulting address falls in a registered range whose `ctx.open` is true and
   whose negotiated features include `UFFD_FEATURE_SIGBUS`; if so, deliver
   `SIGBUS` (`si_code = BUS_ADRERR`, `si_addr` = fault address) to the faulting
   thread instead of allocating a page. This is the hook `mm/memspace` owns.
3. **Fill on COPY/ZEROPAGE.** `fill` resolves `[dst, dst+len)` by copying from
   the user `src` (COPY) or zeroing (ZEROPAGE), installing the pages into the
   registered VMA and waking any faulted thread. It returns `(bytes_resolved,
   optional_tail_error)`; the ioctl reports partial resolution as `EAGAIN`.
   The source copy must go through `kuaccess`/`osvm` (user memory) and must not
   overlap the destination (the ioctl already rejects overlap).
4. **mremap coordination.** `mremap(MREMAP_DONTUNMAP)` is already implemented in
   `src/mmap.rs`; no userfaultfd-specific change is needed there. The retained
   source VMA is what ART registers.

## Execution context

- The ioctls run in task context (syscall path) and may sleep (fill allocates
  pages and copies user memory).
- The fault hook runs in the page-fault path; it must not sleep under a
  spinlock and must respect the address-space lock order.

## Validation

Guest test (T11): create a SIGBUS-mode userfaultfd, `mremap(MREMAP_DONTUNMAP)`
a heap range, register it, touch an unfilled page (expect SIGBUS), resolve with
`UFFDIO_COPY`, and verify the data. This mirrors zeroemu `guest/regress.c`'s
ART CMC coverage.
# FDT-LAYER A-2 closure: GIC authority accounting

Status: closed by OF-RETIRE and PCI-HOME. This note records the final
authority rather than the earlier migration plan.

## Final authority

```text
GIC compatible / controller selection  -> irq_driver::gic::is_gic_compatible
GIC legacy cell + trigger interpretation -> GicXlate::decode_legacy_cells
GIC domain cell + trigger interpretation -> GicXlate::translate (IrqDomainXlate)
raw firmware cells                      -> khal::firmware::pci::PciIntxSpec / FwIrqSpec
```

`GicXlate` is the single GIC cell/trigger interpreter. `is_gic_compatible` is
the single GIC compatible-string predicate. `khal` and `rs-fdtree` return raw
cells only; neither owns a GIC trigger decoder. PLIC remains a separate
controller driver concern and is not routed through the GIC entry.

## Three authorities to one, and the fourth deletion

| # | Authority | Location at the start of OF-RETIRE | Final state |
| --- | --- | --- | --- |
| A | `of` GIC decode | `of::decode_fdt_irq_spec`, `parse_gic_interrupt`, `controller_kind_from` | deleted with the `of` crate |
| B | GIC compatible/version selection | `irq-driver gic/firmware.rs` | retained as the compatible predicate; public `is_gic_compatible` for non-domain consumers |
| C | GIC domain translation | `irq-driver gic/xlate.rs::GicXlate` | retained as the strict domain authority; `decode_legacy_cells` added for raw-cell consumers |
| D | Temporary khal copy | `khal::firmware::pci::parse_gic_trigger` / `parse_gic_interrupt` / `parse_interrupt_by_controller` | **deleted by PCI-HOME** after raw filler + hook switch |

D was introduced by OF-RETIRE when the `of` crate's PCI parser moved to khal.
It was an accounting bridge, not a new design authority. PCI-HOME commit
`0446e802f` replaced it with `PciIntxSpec` plus the aarch64
`GicXlate::decode_legacy_cells` hook.

## Commit trail

```text
c5da38a69  refactor(of): delete the of crate (A removed)
f0147ede2  pci-base skeleton
42eae8262  khal/ACPI produce pci-base host/window types
260ce0756  kdevmanager consumes PciIntxRouteKind
0446e802f  GicXlate public + raw khal INTx + pci_base swizzle hook
70bb461ba  FDT-LAYER A-2 closure docs
<this>     preserve legacy lenient decode + A-2 wording
```

## Behavior boundary

`GicXlate::decode_legacy_cells` is intentionally the **old lenient** entry and
does not call the strict domain translator. It preserves the forms the deleted
`of` path accepted:

- a bare one-cell spec is a raw hardware number with `Unknown(0)`;
- ESPI `type=2` falls through to that bare-number branch;
- reserved/multiple trigger bits become `Unknown(other)` and keep the route;
- the SPI/PPI number cell is not range-checked;
- cells after the first three are ignored.

The strict `GicXlate::translate` remains the only domain path (three cells,
range checks, strict flags). A future strictification of legacy firmware is a
separate behavior-change ticket; it must not be folded into an accounting
migration. This keeps the A-2 compatibility promise and still leaves one GIC
cell/trigger authority for domain consumers.

ACPI `_PRT` remains independent: it publishes `PciIntxRouteKind::Gsi` and does
not pass through the GIC hook. The non-GIC paths are separate from the GIC
entry: riscv64 installs a PLIC raw-cell hook and loongarch64 installs its PCH
PIC legacy fallback. They do not reinterpret GIC cells. A device-tree host
with no usable hook/controller warns or fails the route lookup closed; the
virtio static QEMU ranges are used only when firmware exposed no PCI host at
all, never as a substitute for an existing firmware route.

## Verification

```text
rg -n 'parse_gic_|InterruptTrigger|InterruptControllerKind|InterruptInfo|decode_fdt_irq_spec|decode_irq_cells' arch/khal
-> no output

rg -n 'irq_driver|irq-driver' drivers/base/pci/Cargo.toml drivers/base/pci/src
-> no output
```

The kdevmanager tests cover the installed hook, a device-tree host with no hook,
and the ACPI `Gsi` path; `irq-driver` tests cover the strict legacy decode and
reject a non-GIC firmware node.

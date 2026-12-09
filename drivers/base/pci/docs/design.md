# pci-base — Design

`pci-base` is the PCI bus core's neutral vocabulary and host registry. It
owns `PciHostBridge`, host facts, fixed-capacity windows, legacy INTx route
shapes and the `swizzle_irq` function-pointer hook. It has no firmware parser,
no MMIO/config access, no controller driver and no global registry instance.

Dependencies are deliberately limited to `fwnode` (host identity) and
`irq-types` (trigger/controller vocabulary). Firmware backends fill these
types; `drivers/platform/pci` remains the concrete config-space/BAR transport.
The INTx hook is injected by integration code, matching Linux
`pci_host_bridge.swizzle_irq`, so this crate never imports `irq-driver`.
Current integration forms are architecture-specific: aarch64 installs the GIC
decoder, riscv64 installs the PLIC raw-cell hook, and loongarch64 installs its
PCH PIC legacy fallback. These are choices of the kdevmanager adapters, not
capabilities or architecture contracts of `pci-base`; ACPI hosts leave the
hook `None` and use `_PRT` GSI routes.

## INTx injection contract

`PciHostBridge.swizzle_irq` is the only bus-core extension point for legacy
INTx. Firmware fillers always publish it as `None`; the integrating PCI host
owner installs a capture-free `fn(&PciHostBridge, PciIntxKey) ->
Option<PciIntxRoute>` before the bridge is used.

The hook is called once per key and owns controller selection plus trigger
interpretation for that key. It must be read-only and non-blocking (no
allocation, sleeping, locking or host mutation), return a fully resolved route
when it answers, and return `None` to mean "no route". Callers must treat
`None` as a failure at the INTx boundary, never as permission to try another
decoder. The hook is immutable for the bridge's lifetime; there is no
replace/unregister operation.

`None` is normal for an ACPI host, whose INTx facts come from `_PRT` as
`PciIntxRouteKind::Gsi`. A device-tree host that needs a controller-local route
must have a hook; without one, registration warns and the route lookup fails
closed.

# kdriver — Design

## Purpose

`kdriver` is x-kernel's driver object model crate: the home of the
DriverObject family — driver identity plus generation semantics, the
matcher table surface, and the erased call seam. It is a model crate,
not a manager: the integration assembly (bus wiring, discovery
orchestration, registration bookkeeping) carries its own name,
`kdevmanager`, and consumes this model. The crate currently holds its
contract in the module header (`src/lib.rs`) and no runtime code.

The intended audience is developers moving driver-object code out of
the mixed driver-core body and anyone auditing what belongs to the
model versus the manager.

## Background

Linux separates `struct device_driver` (the object: name, owner, of
match table, probe/remove callbacks — `include/linux/device.h`) from
the core machinery that registers and matches it
(`drivers/base/driver.c:150` `driver_register`). The PRINCIPLES P3
ruling "name is the contract" requires crate names to state that
separation honestly: after the manager was renamed `kdevmanager`, the
`kdriver` name denotes the model object family and nothing else.

## Design decisions

1. **Model, not manager.** kdriver owns object data and behaviour
   declarations (identity, matcher surface, erased call seam); it must
   not grow orchestration, registry, or discovery duties — those are
   `kdevmanager`'s and `drvcore`'s, a split this crate's existence is
   meant to make checkable.

2. **Generation tag (P2 difference).** Driver ids handed across crate
   boundaries carry a generation counter so a stale bind attempt
   against a recycled id fails closed. Linux gets this for free from
   pointer identity; x-kernel's id-keyed registries cannot, so the
   tag is a deliberate, documented addition (difference family P2).

3. **Placement in the layering (P7).** kdriver is part of the model
   foundation (with kdevice, kbus, klifecycle, kclass): upper layers
   may depend on it; it depends only on lower layers and contracts,
   never on subsystem drivers.

## Surface

The crate carries no runtime code: its public surface is the
module-header contract above, and objects join it only through the
responsibilities defined here. Anything that would blur the
model-versus-manager split belongs in another crate.

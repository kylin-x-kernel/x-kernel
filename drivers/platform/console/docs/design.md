# console-driver — Console and Emergency Output Design

## Purpose and Scope

This crate connects kiface-console-api contracts to the platform UART and shares
the early stdout instance with the runtime serial driver.
It separates normal and NMI emergency output and owns optional bounded input storage.

- `src/lib.rs`: Resolves stdout, maps MMIO, implements kiface-console-api contracts, and registers input IRQs.
- `src/serial.rs`: Defines one `SerialPort` per UART, publishes stdout, and shares instances.
- `src/serial/emergency.rs`: Transmits emergency output without taking ordinary locks.
- `src/serial/input.rs`: Stores bounded input and counts software overflow under the port lock.
- `src/ns16550_mmio.rs`: Accesses NS16550 MMIO registers using the stride and width specified by the device tree.
- `src/runtime.rs`: Tracks runtime console devices and the adopted stdout identity.

## Architecture and Algorithms

`runtime::stdout_console` snapshots the adopted stdout handle
(`ClassDevice<CharDeviceImpl>`) under the subsystem lock. Native TTY retains
that handle and performs I/O without holding the registry lock. The owning
serial driver's character-device implementation forwards to the same early
`SerialPort`. The established TTY remains connected to that port.
Kernel normal/emergency output uses the early port through kiface-console-api contracts, not
the runtime registry.

```text
TTY connection -> CharDevice::write -> SerialPort::write_data -> io: SpinNoIrq<SerialIo> -> UART
Emergency output -> SerialPort::write_data_atomic -> EmergencyTx              -> UART
TTY connection -> CharDevice::read -> SerialPort::read_data -> UART
```

Port construction initializes the device and saves its virtual address or I/O-port
base in `EmergencyTx`, outside the lock.
All backends construct with UART interrupt notification masked, including
auxiliary ports without an input action. Polling RX/TX remains usable. The
PL011 and I/O-port 16550 adapters use vendored `init_masked` APIs rather than
enabling RX transiently through the upstream `init` and masking it afterward.
The local MMIO 16550 backend clears DLAB and masks IER before FIFO setup.
For NS16550 MMIO, it also saves the register stride and access width decoded during
the same construction path. When firmware describes the node as
`snps,dw-apb-uart` and the mapping covers the fixed `USR` byte at offset 0x7C,
initialization reads `USR` after the DLAB-clearing `LCR` write to quiesce the
busy-detect source that write can raise. A plain 16550 or a shorter mapping
skips that read, so initialization never probes an undecoded or unmapped
offset.
The stdout instance is published through `LazyInit` after construction;
the early console and runtime driver share one `Arc<SerialPort>`.

Emergency transmission does not access `io`.
Each backend builds a local register handle containing only fixed address information
and calls its nonblocking transmit primitive without initializing the device:
PL011 uses `arm_pl011`'s local `Pl011Uart` handle and `try_putchar`;
the NS16550 backends use `try_send_raw`.
Each transmitted byte is polled at most 100,000 times.
A failure immediately ends output of the current byte slice.
This is an iteration budget, not a wall-clock time guarantee.
Newline and backspace conversions follow the corresponding backend's transmit semantics.

## Input IRQ ownership

The optional console input action is registered through KIRQ's named shared
path with the static display name `serial`. The name is presentation metadata
only; it does not grant removal rights or identify the UART controller. Input
storage, mapping and enablement remain ordered as before, and a failed named
registration retains polled input. The name is covered by the console input
setup unit tests.

## Receive Storage

`SerialIo` owns the backend and optional `SerialInput` under the same port
lock. `SerialInput` uses a `ringbuf::LocalRb` with a fixed 4096-byte heap allocation;
the exclusive port lock makes separate producer/consumer synchronization unnecessary.
Storage preparation allocates outside the lock, rechecks before installation,
and preserves an existing buffer on repeated preparation. No normal receive
operation allocates or grows the buffer.

Collection reads at most 256 hardware bytes, retaining older buffered data and
counting rejected new bytes with a saturating `u64`. Reading consumes buffered
bytes first and, when necessary, samples at most one further hardware batch.
An empty output slice neither consumes input nor reads hardware. Boot and runtime
handles share this state; `getchar` cannot bypass older buffered input.

Software overflow accounting saturates between reports. The native TTY input
consumer calls `take_input_dropped_bytes()` and logs nonzero losses in task
context, outside the UART lock. Reading the report clears only the count, not
buffered data. Before attachment the count accumulates for the initial pass.

Early stdout publication resolves the UART node in the backend-neutral firmware
tree and retains its first `FwIrqSpec`: the exact controller node plus the
complete binding cells. It performs no decoding, mapping or registration; early
console output stays polling. A malformed declaration is reported and leaves
input polled; it never falls back to a legacy device-tree decoder, so a broken
declaration cannot masquerade as an absent one. The x86 I/O-port console
explicitly retains a pre-decoded `Legacy` descriptor because it has no firmware
node; that is a board fact, not a parse-failure fallback.

The runtime boot task calls `kiface_console_api::ConsoleInputSetupIf::prepare_input`
after GP and worker startup, before device discovery can construct N_TTY.
This one-shot attempt prepares storage, maps the IRQ, and installs a shared action.
Firmware declarations map through `kirq::try_map_fwspec`, so the exact controller
node selects the domain and the controller translator interprets the cells;
legacy descriptions map through `kirq::try_map`. Mapping before device
enumeration reuses the same core mapping and trigger metadata, avoiding a
duplicate descriptor that would conflict with the device's mapping.
Absent IRQ metadata or a failed preparation/map/registration keeps polled input
and output available. An already created buffer or mapping is retained on failure:
the mapping may belong to other users, and this path must not disable their line.
There is no retry after the consumer has chosen its input mode.

Input is not guaranteed lossless from firmware handoff through successful
late-init RX activation. Before activation, IRQ collection cannot transfer
bytes into the software ring; without polling, retention is limited to the
hardware FIFO. Late activation preserves remaining FIFO bytes but cannot
recover overflowed input. This is an early-output/late-input boundary, not a
promise to buffer boot-time commands.

Only successful registration enables RX under the port lock. The token and
logical IRQ are then published together; `kiface_console_api::ConsoleInputSetupIf::interrupt_id` reports only
this completed setup, never mere firmware metadata or a mapped descriptor.
This step does not reinitialize or flush the FIFO. Mapping
and action registration do not hold the port lock; the controller line may be
enabled during registration while the UART source is still masked. Emergency
output does not participate in receive activation.
The action acknowledges and collects a receive batch under the port lock, then
wakes the bound input `Waker` after unlocking. A valid non-`UART_IIR_NO_INT`
source is handled even when it carries no RX byte; only a genuinely idle claim
reports unhandled. An unrelated IRQ reports unhandled.

Acknowledging is per-backend and must cover every source that backend claims. A
16550 deasserts its line only by having its source serviced, and the sources that
carry no byte need a register read of their own: a latched receiver error needs
`LSR`, and a DesignWare busy detect needs `USR`. The x86 I/O-port backend reads
`IIR` before collecting: any value other than `UART_IIR_NO_INT` is handled, and
a receiver-line-status event consumes the latched `LSR` state. Only a node whose firmware
compatible is `snps,dw-apb-uart` gets the `USR` read; the register is
DesignWare-specific, not common ground shared by every 16550-compatible part.
Draining the FIFO clears neither, so a backend that can only collect bytes
leaves those asserted — and on a level-triggered input that is an unbounded
storm, not a missed interrupt. Ports without prepared IRQ input retain direct
hardware reads.

The port owns only an optional input `Waker`, not a work handle or CPU routing.
The consumer must supply a non-sleeping, allocation-free IRQ-safe implementation.
TTY supplies a weak notification adapter to its prepared work, so character
processing never executes inline in IRQ. Attachment immediately notifies outside
the port lock to cover pre-attachment bytes and sub-threshold FIFO tails.

Attachment rejects duplicates. Owners serialize attach/detach, detach the
producer, then stop and drain their processing without port or TTY locks. Retained
IRQ clones can still notify after detach; detach alone is not a completion barrier.
Callback resources remain live through this barrier. Last-handle Drop is not a
synchronous barrier. Callbacks must not strongly own their port. The native
console is permanent; dynamic switching and UART hot-unplug are not implemented.

## Stdout Runtime Identity

`register_stdout_console` records the adopted early stdout publication ID in the
existing console subsystem. The character-availability bridge recognizes this
ID even before activation. Auxiliary serial devices remain ordinary character
devices. Removal clears the stdout association as well as the console view.
`stdout_console` snapshots this specific available device. Native TTY retains
that snapshot for access to its original port. Snapshot ownership is not a
hot-unplug barrier.
Devfs uses `stdout_console_id` to exclude this port from auxiliary serial
enumeration. The subsystem exposes no active/default console selection API.

## Calling Constraints and Concurrency

- Normal reads, writes, and input IRQ handling use the port lock and must not be reentered from NMI context.
- Emergency transmission may run in NMI context or while the normal port lock is held.
  It does not allocate or sleep and does not depend on the scheduler, clocks, or IRQ completion.
- MMIO mappings, device power, and transmit configuration must remain valid.
  Emergency transmission does not restore device configuration.
- The emergency path shares only hardware addresses and creates no reference to the locked `Backend`.
- Emergency transmission is not serialized with normal transmission or other CPUs.
  Bytes may interleave or be lost; there is no log buffer, replay, or console ownership takeover protocol.
  This is a best-effort path for diagnostics during shutdown.
- Argument evaluation and `Display`/`Debug` implementations used by `kprint_atomic!`
  must also satisfy the calling context's constraints.

## Lifetime and Validation

Commands, results and coverage limits for the early-output/late-input transition
are recorded in [Console Input Startup Validation](input-startup-validation.md).

`EmergencyTx` does not own a second mapping and does not unmap the device.
A static reference retains the stdout port.
Auxiliary ports follow the device mapping's lifetime; the mapping may be removed
only after all handles have stopped using it.

Regression tests cover routing empty output while both the normal print lock and
serial lock are held, transmission through simulated registers while the port lock
is held, return when hardware remains unready, preservation of configuration
registers, and all three NS16550 access widths.

Late input setup tests use private state and serial storage, substituting only
the fallible storage preparation, IRQ mapping and action registration calls.
They exercise the production ordering and RX activation, without modifying the
live IRQ registry. Coverage includes absent metadata, capacity failure, mapping
failure, rejected/failed registration, retained polled I/O, and no repeated work
after either success or failure. The IRQ form passed to the mapping step is
opaque to these tests; the production mapping of firmware declarations and
legacy descriptors is covered by the IRQ-core and serial integration tests. The
storage failure is a deterministic capacity-overflow result, not a test of
allocator exhaustion recovery.

## System-sleep UART ownership

The kdevmanager serial participant calls SerialPort::suspend_ioport and resume_ioport
on the retained stdout instance. The port lock serializes register snapshots
and recovery; suspend masks RX notifications while keeping polled TX usable
for PM diagnostics. Resume restores the saved UART configuration before normal
producers or device IRQ delivery are admitted. MMIO UART PM is unsupported.

ISA sleep keeps the hardware RX-enable bit in the locked SerialIo snapshot.
Suspending twice or resuming without that snapshot returns BadState; successful
recovery consumes it. Buffered input remains separate from IRQ activation state.

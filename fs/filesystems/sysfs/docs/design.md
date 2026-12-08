# sysfs — Design

## Fallible singleton mount state

Sysfs uses `Once::try_call_once` with SimpleFs's explicit NOWAIT owner policy.
The singleton initialization must not gain synchronous reclaim that can re-enter
sysfs; NOFS/NOIO still permit reclaim and are not a general re-entry exclusion.
Projection setup completes before entering the filesystem Once. Surrounding
projection and mount operations still require task context.

## Fallible directory iterators

SysfsDirectory::child_names returns a KBox iterator with default KERNEL policy.
The projection guard is explicitly dropped before collecting the final name
vector and allocating the iterator. The returned iterator owns its snapshot,
not a projection lock, and requires SimpleDirOps' sleepable-task context.

Kernel unit tests live in `ut-tests/` and are mounted from their original
source modules with `unittest::path_mod_test!` under `cfg(unittest)`.

Named KVFS cdev registrations use the same device-projection tree as hardware
nodes, at `devices/virtual/<class>/<name>` with class/dev links and read-only
identity attributes. Name, class, dev_t and availability come from the cdev
registration handle. The one class-specific attribute is `/sys/class/tty/tty0/active`, which
is projected for the `tty0` registration and reports the fixed VT console (`tty1`, the value
ktty's `VT_GETSTATE` reports); logind's `seat_has_vts()` reads it to decide whether seat0 has
virtual terminals, and without it `CreateSession` rejects a `VTNr`. No other class needs a
per-name attribute, and the projection for every other cdev registration stays generic.
Sysfs subscribes atomically with a registry snapshot, and named add/remove
callbacks rebuild/invalidate the projection after registry locks are released.
Read closures recheck registration availability. These virtual identity uevent
attributes are read-only; hardware DeviceNode uevent behavior is unchanged.

## Block inventory and statistics

`src/block_nodes.rs` projects the block core's registered whole disks at
`/sys/block/<name>/{stat,dev,size,ro}`. `/sys/class/block/<name>` and
`/sys/dev/block/<major>:<minor>` are relative links to that directory. Block
identity comes from the existing block registry rather than kdevice's character
DeviceNode classes. Physical-bus canonical block paths and partition entries
are outside this change's scope.

Device-mapper disks (`dm-<minor>`) additionally project `dm/name` and `dm/uuid`.
These are identified by the `dm-` disk-name prefix, not by a dm-registry probe at
rebuild time: `add_disk` fires the inventory rebuild before
`add_dm_device_with_uuid` inserts the registry entry, so a probe would always miss
the device being added and omit the attribute. ueventd reads `dm/name` after the
`add` uevent to build `/dev/block/mapper/<name>`; the file must exist by then. Its
content is a live read from the dm registry (below), resolved after the insert.

Projection initialization subscribes and snapshots the block inventory under
its registry lock. Notifications re-snapshot under sysfs's existing event and
projection serialization, then invalidate changed dentries after unlocking.
Unchanged directory inodes and static mountpoints retain their identity.

Block attributes are live read callbacks, not frozen projection-time bytes.
Each callback verifies the captured canonical BlockDevice still occupies its
dev_t; a withdrawn device or a replacement with the same number returns ENODEV
through an old open attribute. A read admitted before removal may finish with
its own snapshot. Size/read-only state is sampled from the block core; no driver
I/O occurs when reading an attribute.

Stat renders the 17 Linux fields documented in
https://docs.kernel.org/block/stat.html. Sector counts use fixed 512-byte units,
and cumulative nanoseconds are truncated to milliseconds only at rendering.
The block core owns I/O counts, outstanding requests and timing. Merges and
discards remain zero because neither operation exists in the current core;
explicit flushes have their own count and time. These statistics cover accepted
operations and do not promise that all 17 Linux capabilities are implemented.

## Purpose

`sysfs` provides a Linux-compatible, read-mostly device discovery filesystem.
It projects `kdevice::DeviceNode` facts into `/sys/devices`, `/sys/class`,
`/sys/dev/char`, and `/sys/bus`, and exposes `uevent` attributes for standard
device-management clients. It also projects block registry identity and live
disk I/O statistics.

## Responsibilities

- Project registered whole disks and render live block-core statistics.
- Project device-core node assignments into Linux-compatible device, class,
  bus, driver, and character-number paths.
- Render read-only attributes and relative symlinks from owned snapshots.
- Validate `uevent` action writes and pass them to the shared kobject event
  publisher. The action is parsed as `kobject_action_type` does: one trailing
  newline or NUL is dropped, the action is the token before the first single
  space (`udevadm trigger` writes `add <uuid>`), and any other whitespace is
  part of the token, so a tab or an embedded newline is refused with `EINVAL`.
- Apply Linux-compatible permissions: ordinary attributes are `0444` and
  writable `uevent` attributes are `0644`.

## Non-responsibilities

`sysfs` does not discover hardware, bind drivers, assign class indices,
allocate device numbers, create `/dev` nodes, or publish automatic lifecycle
events. `kdevice` owns node identity and lifecycle ordering,
`kdevice-uevent` publishes automatic events, `kclass` publishes runtime
capabilities, and devfs independently projects the same facts into `/dev`.
KVFS owns generic pathname, inode, mount, and permission enforcement. This
crate does not parse firmware, access hardware, or implement userspace udev
policy.

## Scope

The production implementation is in `src/lib.rs` and `src/block_nodes.rs`. It owns filesystem registration,
the singleton superblock, device projection, dynamic tree lookup, symlink
construction, input attributes, and user-triggered uevent files.

## Architecture

```text
kclass input/display activation
              │
              ▼
    kdevice DeviceNode registry
              │ Added / Removing / Removed + snapshot
              ▼
 DEVICE_PROJECTION: Mutex<nodes + cached tree>
              │ per-node RwLock access gate
              │ rebuild + targeted dentry invalidation
              ▼
/sys/devices/<bus path>/...       canonical objects
/sys/class/{input,drm}/...        class links
/sys/dev/char/<major>:<minor>     number links
/sys/bus/<bus>/drivers/<driver>   bus/driver projection
              │ write action to uevent
              ▼
kdevice-uevent -> NETLINK_KOBJECT_UEVENT group 1
```

The physical path is derived from `kdevice::DeviceLocation`. PCI devices use
`pciSSSS:BB/SSSS:BB:DD.F`; MMIO and other platform devices use stable platform
paths. The allocated class index, `DeviceNumber`, `devname`, driver identity,
and input metadata all come from the same `DeviceNode` snapshot.

## Filesystem layout

For an input device the canonical object is:

```text
/sys/devices/<physical>/input/inputN/
├── name, phys, uniq, properties
├── id/{bustype,vendor,product,version}
├── capabilities/{ev,key,rel,abs,msc,sw,led,snd,ff}
├── subsystem -> /sys/class/input (relative link)
├── uevent
└── eventN/
    ├── dev
    ├── device -> ..
    ├── subsystem
    └── uevent
```

DRM uses `/sys/devices/<physical>/drm/cardN` with `dev`, `device`, `subsystem`,
and `uevent`. Class and character-number entries are relative links to these
canonical objects. `relative_symlink` computes links from source and target
components, so link depth follows the actual paths. Each connector also gets a
`class/drm/cardN-<connector>` link to its own directory, which carries `status`,
`dpms`, `modes`, `enabled`, and raw `edid`; linking the connector to the card
would hide those attributes. The class tree therefore contains `class/drm/cardN`
for the card, `class/drm/cardN-<connector>` for each connector, and
`class/drm/renderD<minor>` for the render minor; `dev/char/<major>:<minor>` links
point back to the canonical device directories.

Every device directory also carries its own `uevent`. PCI devices report the
`PCI_*` identity Linux publishes; platform devices (MMIO, firmware node, static)
report `DRIVER` and a `MODALIAS=platform:<leaf>` line. The platform attribute is
not decoration: libdrm's `drmParseOFBusInfo`/`drmParseOFDeviceInfo` read
`OF_FULLNAME`/`OF_COMPATIBLE_N` first and fall back to `MODALIAS`, returning
`ENOENT` when neither is present. A missing `uevent` makes `drmGetDevices2` drop
the node silently, so DRM clients fail with "no drm device found" even though
`/dev/dri/cardN` exists.

The root also supplies `/sys/fs/cgroup` and `/sys/fs/bpf` mountpoints required
by boot filesystem setup.

## Initialization and state

Boot initializes the projection before driver discovery, independently of the
first sysfs mount. Initialization subscribes to `kdevice::DeviceNodeEvent` and
receives the current node snapshot atomically. It never turns that snapshot
into synthetic add events. Mount-time initialization is only an idempotent
fallback for nonstandard callers.

An add callback inserts the projection before the device lifecycle coordinator
publishes its add event. Removal first changes the shared node state to
unavailable. The `Removing` callback takes the projected device's access gate
exclusively, which waits for in-flight attribute reads or uevent writes. The
coordinator then publishes remove while the path still exists, and `Removed`
finally deletes the projection. A removing node remains reserved in `kdevice`,
so a replacement with the same `DeviceNodeKey` cannot interleave with this sequence; distinct publications of one DeviceId are separate projections.

Each add or remove rebuilds the generated path tree once. A structural diff
identifies the highest changed paths and invalidates only those cached dentries.
Each live directory also owns a persistent inode reused across rebuilds and
cache races. Unchanged directories therefore retain their VFS identity; in
particular `/sys/fs`, `/sys/fs/cgroup`, and `/sys/fs/bpf` remain stable
mountpoints.

## Uevent protocol

Writing one of `add`, `remove`, `change`, `move`, `online`, `offline`, `bind`,
or `unbind` to a device `uevent` file publishes a NUL-delimited kernel message.
Every message carries `ACTION`, `DEVPATH`, `SUBSYSTEM`, and a netlink sequence
number. Character-device events also carry `MAJOR`, `MINOR`, and `DEVNAME`;
DRM events carry `DEVTYPE=drm_minor`. Input parent events carry product,
identity, and capability properties. `NAME`, `PHYS`, and `UNIQ` replace control
characters before framing, so driver text cannot create additional fields.

Ordinary generated attributes use mode `0444`. `uevent` uses `0644`, matching
Linux's root-writable, globally readable convention. VFS permission checks
therefore reject writes to identity and capability attributes before their
read-only callbacks run.

## Execution context and concurrency

Boot initialization, directory lookup, uevent file I/O, and device callbacks
run in normal task context. They may allocate and acquire sleepable locks and
are not suitable for interrupt context. One mutex protects both the device map
and generated path tree. Each projected device also has a reader-writer access
gate shared by every attribute callback. A lookup clones only the selected
entry, then releases the projection mutex before VFS objects perform user I/O.

Dynamic directories use normal dentry caching to preserve inode and mountpoint
identity. Lifecycle changes call KVFS targeted invalidation for changed paths,
including cached negative entries. Existing open attribute files keep their
inode object but return `ENODEV` after removal starts. One event mutex keeps a
tree update and its cache invalidation ordered against other device callbacks.

## Design decisions

- sysfs consumes `kdevice` facts directly and is a peer of devfs. Boot installs
  the sysfs projection before discovery, so device events do not depend on
  filesystem mount order.
- One device-core allocation authority keeps `/dev` and `/sys` indices,
  numbers, and names identical.
- A generated tree keeps the implementation small while preserving dynamic
  semantics. It is rebuilt only for lifecycle changes, so repeated path lookup
  does not reformat every device attribute. Device counts are bounded by the
  kdevice node-class pools.
- Relative links are computed rather than encoded with fixed `../` counts.
- Capability files use Linux's high-word-first hexadecimal format.
- Uevent files use a command-file operation so one node supports readable
  properties and validated action replay.

## DRM class entries

A DRM card is projected as `class/drm/cardN` (and `renderD*`) from the card's
device node. The connector is projected next to it, as Linux does: a symlink
`class/drm/cardN-<connector>` into the card's device directory plus a
`cardN-<connector>/` directory carrying `status`, `dpms`, `modes`, `enabled`
and `edid`. The attribute contents are the connector snapshot the DRM class
device supplies when it is published (`DrmDeviceNodeMetadata`), so sysfs never
reaches into the display driver itself: a device that stops reporting a
connector stops has its entry removed with the node, and a card that has no
connector metadata gets no connector entry.

## System device projection

`/sys/devices/system/{cpu,memory}` is synthesized from `kdevice`'s system
device registry. Directories exist only for present devices. All attributes are
read-only: `cpuN/{online,present,possible}`, `memoryN/{phys_index,state,online}`,
global `cpu/{online,possible}`, `memory/{online,possible}`, and
`memory/block_size_bytes`. CPU sets use cpulist formatting and memory sets use
Linux's hex block bitmap. This layer is a snapshot projection; state-changing
hotplug is deliberately outside it.

System devices have no major/minor number and no `/dev` node. Attributes are a
separate `TreeEntry::SystemAttribute` variant carrying the device ID, kind and
permission, because ordinary attributes are hard-wired read-only.

# kproperties — WIRING 需求

本 crate 已实现 `prop_area` 格式/trie/serial 发布/`ro.*` 强制/property-service
协议/init 集成接口，但**尚未接入 workspace 与内核启动**。本文件列出接线层
（parent）需要做的改动。本 crate 作者被禁止编辑 root Cargo.toml/Kconfig、
api/kfeat、aosp/Kconfig 及其它 crate，故这些改动留给接线层。

## 1. Workspace 成员与依赖

root `Cargo.toml`：

```toml
[workspace]
members = [
    # ...
    "aosp/kproperties",
]

[workspace.dependencies]
# Internal: Android (AOSP)
kproperties = { path = "aosp/kproperties" }
```

## 2. Kconfig

`aosp/Kconfig`（menu "Android (AOSP)"）内追加：

```kconfig
source "aosp/kproperties/Kconfig"
```

`KFEAT_AOSP_PROPERTIES`（depends on KFEAT_FS，default n）经 xconfig 自动映射为
cargo feature `aosp_properties`（与 `KFEAT_AOSP_BINDER` → `aosp_binder` 同机制）。

## 3. api/kfeat

`api/kfeat/Cargo.toml`：

```toml
[features]
# Android system properties (prop_area + property service)
aosp_properties = ["dep:kproperties"]

[dependencies]
kproperties = { workspace = true, optional = true }
```

并把 `"kproperties"` 加入 `[package.metadata.cargo-shear] ignored`（feature-edge
选择，无直接代码引用）。

若希望像 kbinder 一样由 devfs 发布节点，可再加 `devfs/aosp-properties` feature
边（见 §5），并在 devfs 侧加对应 optional dep 与节点模块。

## 4. 依赖说明（与任务给定 dep 集的差异）

本 crate 实际使用的 workspace deps：`kvfs`、`memfs`、`kcred`、`ksync`、`log`、
`unittest`。

- **新增 `ksync`**：writer 串行化与 `MemStore` 内部可变需要睡眠 Mutex；
  `kvfs` 未公开 re-export Mutex，故必须直接依赖 `ksync`。这是任务给定 dep 集
  （kvfs/memfs/kfd/kfutex/posix-types/kcred/log/unittest）之外的唯一新增。
- **未直接用 `kfd`/`kfutex`/`posix-types`**：它们属于接线层职责——
  - `kfutex`：共享 futex 唤醒（`WakeHook` 实现，见 §6）；
  - `kfd`/`kprocess`：把 area 文件 fd 安装进进程、`current_files`；
  - `posix-types`：socket 传输的用户内存拷贝（`UserPtr`）；
  - `knet`：AF_UNIX property-service socket（见 §5）。
  核心 crate 不依赖它们，避免越权拥有进程/fd/网络状态（AGENTS 所有权边界）。

## 5. 设备节点与 socket（devfs / knet）

- **`/dev/__properties__`**：挂载 tmpfs，把 `FileStore::file()`
  （`Arc<VfsFile>`）发布为其中的属性区文件。进程以**只读** mmap 映射该区
  （bionic `__system_property_area_init`）。单区模型见 docs/design.md 限制。
- **`/dev/socket/property_service`**：AF_UNIX SOCK_STREAM 监听（knet）。
  传输层把收到的字节喂给 `PropertyService::handle(&mut buf)`，把返回的
  `Some(reply)` 写回对端；`None` 表示等待更多字节。v1 无回复（空 Vec）。
  socket 的创建/权限/SELinux 检查由接线层负责。

## 6. futex 唤醒（WakeHook 实现）

核心 `set` 在发布后调用 `WakeHook::wake(offset)`，offset 为变化的绝对 area
偏移（记录 serial 或 area serial=4）。接线层实现一个 `WakeHook`：

- 由 area 后端对象（shmem inode/pagecache object）+ page_index +
  offset_in_page 构造 `kfutex` 共享 `FutexKey`（`FutexKeyKind::Shared`）；
- 调 `kfutex::global_table().wake(key, usize::MAX, u32::MAX)`。

注意：核心不解析 futex key（需要进程/VMA 上下文）。`wake` 在 writer 锁内被
调用，实现**不得**反向获取 kproperties 的锁或睡眠于其持有的锁（锁序）。

## 7. init 集成接口

boot 接线（sleepable task 上下文，VFS/shmem 就绪后）：

```rust
let area = Arc::new(kproperties::new_file_area(cred)?);
let wake: Arc<dyn kproperties::WakeHook> = Arc::new(MyFutexWake::new(&area));
let service = kproperties::PropertyService::new(area.clone(), wake);
// 读 build.prop 等文件内容后：
service.apply_lines(&prop_file_bytes);
// socket 传输循环：
let reply = service.handle(&mut rx_buf);
```

- `new_file_area` 分配 1 MiB shmem 区并初始化 header。
- `PropertyService::{set,get,handle,apply_lines}` 是 init 的直调/帧式入口。
- `area.store().file()` 取后端文件用于只读映射。
- bionic `__system_property_area__` **无需** auxv/特殊符号：bionic
  `__system_property_area_init()` 直接 `open("/dev/__properties__")` + `fstat` +
  只读 `mmap`，读取 `prop_area` header。契约就是本 crate 已创建的
  `/dev/__properties__` 节点（content file 与内核 backing 同一 inode），进程加载层
  无需额外接线（第五波已确认，见 `process/kexec/WIRING.md`）。

## 8. 验证

```bash
cp platforms/kplat-aarch64/qemu_defconfig .config
# 启用 KFEAT_AOSP_PROPERTIES=y
make defconfig
make build
make clippy
make unittest UNITTEST_CRATE=kproperties
```

单测（`ut-tests/area.rs`、`ut-tests/service.rs`）用 `MemStore`，无需 boot/VFS，
覆盖 trie/serial/只读/长值/区满/协议 v1-v2/行解析。`FileStore`/socket/futex
路径需接线后 guest 验证。

## 9. 当前状态

- 已实现：area 格式/trie/serial/ro/长值、MemStore/FileStore、协议编解码、
  PropertyService、build.prop 行解析、def_test 回归、design/security 文档。
- 第一波已接：workspace member/dep、kfeat feature、Kconfig source。

## 10. 第二波接线状态（已完成）

新增 `src/wiring.rs`（boot 集成层），把核心 crate 留开的钩子全部接上：

- **`/dev/__properties__`**：`start()` 用 `Filename::open_with_flags_at`
  （`O_RDWR|O_CREAT|O_EXCL`，mode 0o444）在 devtmpfs 根创建一个 content file
  并 `truncate(AREA_SIZE)`，再以 `FileStore::from_file` 包装。**发布节点与内核
  backing 是同一 inode**（devtmpfs content file），进程只读 open+mmap 即看到
  内核发布的字节（bionic `__system_property_area_init`）。这取代了 §5 设想的
  “独立 shmem 文件 +  graft 进 devfs”：content file 走标准 VFS create 路径，
  mmap/read/futex 都经其 pagecache address_space，无需跨 sb graft。
  `FileStore::new`（独立 shmem）保留给测试/替代 bring-up。
- **futex WakeHook**：`FutexWake` 持 `file.mapping().object_id()`
  （`VmObjectId`），`wake(offset)` 把绝对偏移拆成 page_index/offset_in_page，
  经新增的 `kfutex::FutexKey::shared(object, page_index, offset_in_page)`
  构造共享 key，调 `global_table().wake(key, usize::MAX, u32::MAX)`。
  wake 在 area writer 锁内被调，只取 kfutex bucket 锁，不反取 kproperties 锁
  （锁序：area writer → futex bucket）。
- **`/dev/socket/property_service`**：AF_UNIX SOCK_STREAM，`bind_with_cred`
  (0o666) + `listen_with_credentials`，`ktask::spawn_with_name` 起 accept/serve
  线程；每连接把字节喂 `PropertyService::handle(&mut pending)`，非空 reply 写回
  （v1 空 reply 不发）。模式参考 klogd service.rs。
- **build.prop 预加载**：`load_build_props` 尝试读 `/system/build.prop`、
  `/vendor/build.prop`、`/product/build.prop`、`/system_ext/build.prop`、
  `/default.prop`，存在才 `apply_lines`；缺失跳过（真实分区由 init 挂载后再加载）。
- **Boot 调用点**：`#[macros::register_init] register_property_service` 把
  `start_late`（包装 `start()`，失败仅 warn）注册到 `kruntime::register_late_init`。
  kruntime 在 fs/net 就绪后、spawn PID 1 前 drain（`#[cfg(not(unittest))]`）。
  **无需**改 root Cargo.toml/Kconfig/api/kfeat/entry。
- 新增 crate 依赖：kalloc-types/kerrno/kfutex/knet/kprocess/kruntime/ktask/
  linux-raw-sys(general)/macros/memaddr/memspace。
- 新增 `ut-tests/wiring.rs`：`page_coords` 偏移拆分回归。
- 仍待后续：多 context/serial 文件映射（当前单区）；SELinux 属性访问控制
  （kselinux 接线）。bionic property area 经 `/dev/__properties__` mmap 访问，
  已确认无需 auxv/符号暴露（第五波）。
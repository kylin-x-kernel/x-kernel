# kproperties — 安全与可靠性分析

## 信任模型

- **内核侧调用者**（init/接线层）：可信。`set`/`get`/`new_file_area` 由内核
  bring-up 路径调用，名字/值来自 build.prop 或受控的 property-service 请求。
- **property-service 请求**：部分可信。socket 对端是用户态进程，请求字节
  （名字/值/长度前缀）不可信，必须在编解码与 `set` 边界校验。
- **用户态读者**：不受本 crate 信任边界约束——它们只读映射字节，不进入内核。
  发布协议保证它们不会读到撕裂值，但本 crate 不防止读者读取已发布的属性。

## 外部边界 / 攻击面

| 边界 | 来源 | 校验 |
|---|---|---|
| property-service v2 长度前缀 | 用户态 socket | `u32_at`/`take_str` 用 `.get()` 边界检查，`checked_add` 防溢出；不完整帧等待，越界拒绝 |
| v1 固定字段 | 用户态 socket | 仅在 `buf.len() >= 128` 时切片；NUL 截断 |
| 属性名 | 请求/build.prop | `is_valid_name`：非空、无首尾 `.`、无 `..`、字符集 `[A-Za-z0-9._-@:]` |
| 属性值长度 | 请求 | 非 `ro.*` 且 ≥92 拒绝；长值仅 `ro.*` |
| `PropStore` 偏移 | 内部 | 所有读写经 `read_at`/`write_at` 边界检查；越界返回 `InvalidInput` |

不交互：MMIO/PIO、DMA、FFI、内联汇编、bootloader/firmware/DT/ACPI、设备输入、
中断。唯一外部数据来源是 IPC（property-service socket）与文件系统内容
（build.prop，由接线层读入后喂给 `apply_prop_lines`）。

## unsafe 代码清单

无。本 crate 不含 `unsafe`。共享内存的跨进程可见性由 `core::sync::atomic::fence`
与后端（memfs/pagecache）的既有映射保证；本 crate 不做裸指针解引用。

## 内存安全不变量

- 所有 trie/记录偏移落在 `[0, AREA_SIZE)`；`alloc` 保证 bump 指针不越过
  `AREA_SIZE - HEADER`。
- `prop_info.value` 写入不超过 92 字节；更新时补齐到 92，`copy_from_slice`
  源长度 < 92（由 `set` 的长值检查保证）。
- 长值相对偏移 `long.wrapping_sub(info)` 为正（long 在 info 之后分配），
  `get` 读回上限 4096，防止越界扫描。
- 名字/值长度转 u32 前受 `AREA_SIZE` 约束，不会溢出。

## 线程安全

- `PropArea<S>`：`S: Send + Sync`，`writer: Mutex<()>` Send+Sync → 整体
  Send+Sync，可 `Arc` 共享。
- `MemStore`：`Mutex<Vec<u8>>` 内部可变，`&self` 读写安全。
- `FileStore`：`Arc<VfsFile>`，VfsFile 自身 Send+Sync。
- 用户态读者无锁，依赖 Release/SeqCst 发布协议；内核写者由 writer 锁串行。
- `WakeHook` 在 writer 锁内调用，实现须避免锁序反转（见 design.md 并发模型）。

## 威胁分析

| 威胁 | 触发 | 影响 | 应对 |
|---|---|---|---|
| 恶意长度前缀越界读 | v2 请求 len 超大 | 信息泄露/panic | `.get()` + `checked_add` 边界检查，越界返回 None/拒绝；无 unwrap |
| 畸形名字注入 | 非法字符/`..` | trie 结构破坏 | `is_valid_name` 白名单拒绝 |
| 非 ro 长值耗尽区 | 大量 ≥92 值 | 区满 DoS | 非 ro 长值拒绝；`alloc` 满返回 None → INVALID_VALUE |
| 撕裂读 | 读者与写者并发 | 读到半更新值 | dirty-bit + SeqCst 发布；新节点先写后链接（Release） |
| ro 属性被覆盖 | 二次 set ro.* | 启动状态被篡改 | 已存在 ro.* 返回 READ_ONLY，首写生效 |
| futex 唤醒锁序反转 | WakeHook 反取 writer | 死锁 | 契约要求 wake 不反取本 crate 锁；接线层审计 |
| 区满后继续写 | bump 指针到顶 | 分配失败 | `alloc` 边界检查返回 None，set 返回 INVALID_VALUE，不越界 |

残余风险：本 crate 不做 SELinux 属性访问控制（`property_service` 的
SELinux 检查由接线层/kselinux 负责）；当前任何能连到 socket 的进程都可尝试
set，权限控制是接线层职责。

## 故障模式与影响分析（FMEA）

| 故障 | 局部影响 | 系统影响 | 处理 |
|---|---|---|---|
| store IO 错误 | 单次 set/get 失败 | 该属性未更新 | 返回 INVALID_VALUE / Err，warn 日志，不 panic |
| 区满 | 新属性插入失败 | 后续 set 失败 | INVALID_VALUE，已有属性仍可读 |
| 不完整请求帧 | 等待更多字节 | 无 | 返回 None，保留缓冲 |
| 未知命令 | 清空缓冲 | 该连接帧同步重置 | 回 INVALID_NAME |
| FileStore 短读/短写 | 区不一致 | 读写失败 | 返回 InvalidInput（区已预分配，短 IO 视为异常） |

## 故障管理

错误经 `VfsResult`/`?` 传播；`set` 把内部错误映射为协议状态码并 warn。
无 panic/unwrap/expect（生产路径）。测试路径使用 unittest assert 与 unwrap
（与仓库其它 ut-tests 一致）。无锁中毒恢复需求（ksync Mutex 不中毒）。

## 隐私分析

属性值可含设备标识（ro.serialno、ro.build.fingerprint 等）。本 crate 按
bionic 语义全局只读共享这些值；不额外收集/外传数据。敏感属性的访问控制
（SELinux）不在本 crate，由接线层负责。

## 已知限制

- 单区模型（mirror zeroemu）：Android 实际 `/dev/__properties__` 含多文件
  （per-context/serial）；本 crate 提供一个 1 MiB 区，多上下文映射是接线层/
  后续工作。
- 无 SELinux 属性访问控制；socket 权限由接线层。
- futex 唤醒、AF_UNIX socket、devfs 节点、进程映射均由接线层提供（WIRING.md）。
- `FileStore` 每次 4 字节读写走 VfsFile read_from/write_from，bring-up 正确但
  非最优；后续可换直接映射 store。
- 长值读回上限 4096（mirror zeroemu）。

## 审计清单

- [ ] 所有用户态来源长度/偏移经 `.get()`/`checked_add` 校验，无 unwrap。
- [ ] `is_valid_name` 白名单与 ro/长值规则与 bionic 一致。
- [ ] 发布协议 fence 顺序：新节点 Release，更新 SeqCst（backup→dirty→write→publish）。
- [ ] `alloc` 不越过 `AREA_SIZE - HEADER`；value 写入 ≤92。
- [ ] writer 锁内不调用可能反取本 crate 锁的 WakeHook。
- [ ] 无 unsafe；无生产路径 panic/unwrap/expect/todo/unimplemented。
- [ ] 错误经 `?`/状态码传播，日志级别匹配（warn）。
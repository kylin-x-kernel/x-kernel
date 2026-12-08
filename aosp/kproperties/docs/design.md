# kproperties — 设计文档

## 定位

`kproperties` 是 X-Kernel 的 Android 系统属性栈：bionic 兼容的共享 `prop_area`
（1 MiB shmem _region，内含 `prop_bt` trie 与 `prop_info` 记录）、serial
dirty-bit 发布协议、只读属性（`ro.*`）强制，以及 property-service 请求协议
（v1/v2）。它是 Android init 在 `/dev/__properties__` 与
`/dev/socket/property_service` 上 normally 提供的能力的内核侧。

依赖它的子系统：AOSP bring-up 接线层（devfs 节点、knet AF_UNIX 传输、kfutex
共享唤醒、init）。它消费 `memfs`/`kvfs` 的后端文件与 `ksync` 的睡眠锁。

## 背景

AOSP 用户态（bionic `__system_property_*`、init、servicemanager）依赖一个
所有进程只读映射的共享属性区，以及一个设置属性的 socket 服务。读者必须无锁：
属性读取是极热路径。bionic 用 trie + serial dirty-bit 协议保证读者要么看到旧值、
要么看到完整新值，绝不看到撕裂值。本 crate 以 no_std clean-room 方式复刻该
格式与协议，参照 zeroemu `src/kernel/properties.rs`（Apache-2.0，
commit `752b8ca9e812dd38c002967b672125c1bdfa77f3`）。

## 范围

- `src/area.rs`：`prop_area` 字节格式、`PropStore` 后端 trait、`MemStore`
  （测试/早期 bring-up）、`FileStore`（生产 shmem 文件）、trie 插入/查找、
  serial 发布、`ro.*` 强制、`WakeHook`。
- `src/service.rs`：v1/v2 请求编解码、build.prop 行解析、`PropertyService`
  init 集成接口。
- `src/lib.rs`：re-export 与 `new_file_area` 便捷构造。
- `ut-tests/`：trie/serial/只读/长值/协议/行解析回归。
- `WIRING.md`：workspace/kfeat/Kconfig/devfs/socket/futex/init 接线需求。

## 架构

```text
                 readers (userspace, lock-free)
                   │  read-only mmap of the 1 MiB area
                   ▼
   ┌───────────────────────────────────────────┐
   │  PropArea<S: PropStore>                    │
   │    store: S   (MemStore | FileStore)       │
   │    writer: Mutex<()>  (kernel-side only)   │
   │    trie: prop_bt nodes + prop_info records │
   └───────────────────────────────────────────┘
        ▲ set/get                      ▲ handle_request
        │                              │
   PropertyService<S>            transport (knet AF_UNIX,
   area + WakeHook                 /dev/socket/property_service)
        │                              │
        └──────── init / wiring ───────┘
                   │ wake(offset)
                   ▼
             kfutex shared wake (wiring layer)
```

`PropArea` 拥有格式与协议；`PropertyService` 把传输字节驱动到 area；
`WakeHook` 把发布事件交给接线层的 futex 唤醒。socket/节点/映射本身不在本 crate。

## 调用约束 / 执行上下文

- `PropArea::new`/`set`/`get`、`FileStore::new`、`new_file_area` 需要**可睡眠
  task 上下文**（IRQ/抢占开启）：`writer` 是睡眠 mutex，`FileStore` 的
  read/write 走 pagecache 可能睡眠，`FileStore::new` 走 VFS create/open/truncate。
- **不可**在 IRQ/softirq、spinlock 持有期间、或非睡眠 RCU 临界区调用。
- `MemStore` 路径不依赖 VFS/进程，可在 unittest 中直接运行。
- 读者（userspace）不调用本 crate；它们直接读映射字节，靠发布协议保证一致性。
- 早期 boot：`FileStore::new` 需要 tmpfs/shmem 与 VFS 已就绪；`MemStore` 无此依赖。

## 状态机

`prop_info.serial`（低 24 位为发布计数，bit0 为 dirty，高字节为值长度）：

```text
  new_info:  serial = len<<24            (计数 0，偶，已发布)
  update:    backup old → SeqCst
             serial |= 1                 (奇，dirty)
             write new value → SeqCst
             serial = len<<24 | ((dirty+1) & 0xffffff)   (偶，已发布)
  long ro:   serial = (LONG_ERROR.len()-1)<<24 | LONG_FLAG  (只读，不更新)
```

area serial（absolute offset 4）每次成功 set 自增，供
`__system_property_wait(nullptr)` 唤醒。

## 算法流程

- **查找/插入**（`find`）：按 `.` 拆分名字，每个分量一层 trie；同层兄弟是按
  `cmp_prop_name`（短名优先，再按字节）排序的二叉搜索树。`Insert` 模式下
  bump 分配缺失节点并先写内容后链接（Release fence）。
- **设置**（`set`）：校验名字 → `ro.*` 且已存在则 `READ_ONLY` → 非 ro 长值
  （≥92）则 `INVALID_VALUE` → 持 writer 锁 → Lookup 判存在 → 存在则 update，
  不存在则 Insert → bump area serial → wake。
- **更新**（`update`）：备份旧值到 data[BT] → SeqCst → 置 dirty → 写新值
  （补齐 92）→ SeqCst → 发布偶计数。
- **长值**：`ro.*` 且 ≥92 时，记录后另分配真实字节，`value` 存 `LONG_ERROR`
  哨兵，`value+56` 存相对偏移；`get` 据此读回真实长值（上限 4096）。
- **协议**（`handle_request`）：v2 = cmd `0x00020001` + (len,name) + (len,value)，
  回 u32 status；v1 = 128 字节 `prop_msg`，无回复；未知 cmd 清空缓冲并回
  `INVALID_NAME`；不完整帧返回 `None` 等待更多字节。

## 并发模型

- 内核侧写者由 `writer: Mutex<()>` 串行化；`get` 也持该锁（内核读不是热路径）。
- 用户态读者**无锁**：新节点先写后链接（Release），值更新走 dirty-bit +
  SeqCst 发布。fence 保证核写者对共享页的存储顺序对读者可见。
- 锁序：`writer` → store/pagecache。不在 writer 锁内再取本 crate 其它锁。
- `WakeHook::wake` 在 writer 锁内调用；接线层实现不得反向取 writer 锁或睡眠
  于本 crate 持有的锁（避免锁序反转）。

## 设计决策

1. **字节格式而非 repr(C) 结构**：trie/记录布局由偏移与 little-endian 读写
   显式表达，避免用户 ABI 结构体布局假设（CG-005），也便于在任意 `PropStore`
   上运行。
2. **`PropStore` trait 分离后端**：`MemStore`（Mutex<Vec>）让核心逻辑无需
   boot 即可单测；`FileStore`（Arc<VfsFile>）用已验证的 read_from/write_from
   接入 shmem，供只读映射。拒绝把 trie 逻辑直接绑死在 pagecache 上。
3. **`FindMode` 枚举而非 bool**：遵守 CG-030，Lookup/Insert 语义显式。
4. **WakeHook 抽象 futex**：共享 futex key 需要进程/VMA 上下文（memspace/
   kprocess），不在本 crate 依赖范围；核心只报告变化的 area 偏移，接线层解析
   key 并唤醒。拒绝在核心里伪造 futex key。
5. **socket 传输外置**：AF_UNIX 需要 knet（不在依赖范围）；本 crate 拥有协议
   编解码与 `PropertyService` 接口，传输由接线层喂字节。
6. **clean-room + zeroemu 参考**：格式/协议是 bionic 的；不复制 GPL 代码。

## Drop / 资源释放

- `MemStore` 的 Vec 随 `PropArea` drop 释放。
- `FileStore` 持 `Arc<VfsFile>`；最后一个引用 drop 时关闭文件，shmem inode
  在无映射/引用后由 memfs 回收。area 无独立 teardown 钩子；进程退出不需要
  释放属性（属性是全局持久状态）。
- `PropertyService` 持 `Arc<PropArea>` 与 `Arc<dyn WakeHook>`，drop 仅减引用。
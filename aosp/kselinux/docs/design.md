# kselinux — 设计文档

## 定位

`kselinux` 是 X-Kernel 的 Android SELinux **personality**（个性层），为 AOSP 用户态
提供 libselinux 所见的内核侧 SELinux 接口：SID 内化、进程/线程/socket 安全上下文、
`/proc/<pid>/attr` 数据、selinuxfs 节点、CIL 策略解析、`security.selinux` 文件标签
与 exec 域转换。

当前里程碑为 **permissive**：跟踪并上报 context/transition，但**从不拒绝访问**。
enforcing（AVC + 完整 class/perm 覆盖）是后续里程碑。

依赖本子系统的（集成阶段接线，见 `WIRING.md`）：`kvfs`（xattr/namei/inode、
selinuxfs 投影）、`kprocess`（exec/cred/fork/exit）、`knet`（socket）、`kbinder`
（事务安全上下文）。本 crate 不拥有 VFS/进程/socket 状态，只消费宿主 hook 提供的
身份（PID/TID）与 xattr 字节。

## 背景

AOSP 的 init、servicemanager、zygote、system_server 与 app 沙箱都假设内核提供
SELinux。X-Kernel 没有现成 LSM 框架。直接移植 Linux SELinux 会引入 GPL 代码，与
项目 Apache-2.0 发布许可冲突。因此采用 clean-room 方式，参考 Apache-2.0 的
[zeroemu](https://github.com/zeroemu/zeroemu)（commit
`752b8ca9e812dd38c002967b672125c1bdfa77f3`）`src/kernel/selinux.rs` 与
`src/kernel/selinux/policy.rs` 的行为，重写为 X-Kernel `no_std` 所有权模型。

permissive 先行：先把 labeling/transition 数据面跑通，让 Android 用户态能启动；
拒绝逻辑（enforcing）留到 AVC 与策略覆盖完整后再开。

## 范围

| 文件 | 职责 |
|---|---|
| `src/lib.rs` | 全局 personality 状态、公共 API、exec/attr/file-label  glue、selinuxfs 读写 |
| `src/sid.rs` | SID 内化表（`SidTable`），SID 0 = none |
| `src/context.rs` | `ProcSec`/`ThreadSec`/`ContextStore`、attr 索引、attr 读、socket 标签 |
| `src/policy.rs` | 策略模型（class/type/attr/role/user/bool/sid/cap/transition）与 context 代数 |
| `src/cil.rs` | CIL s-表达式解析与策略构建（纯 alloc，容错跳过） |
| `src/selinuxfs.rs` | selinuxfs inode 布局、节点读内容、write-then-read 事务、请求辅助 |
| `ut-tests/` | `#[def_test]` 覆盖 CIL/SID/transition/context/selinuxfs |
| `WIRING.md` | LSM hook trait/接口需求与集成接线步骤 |

## 架构

```text
                 宿主 hook（集成阶段接线，见 WIRING.md）
   kvfs ── xattr/label ──┐
   kprocess ── exec/fork/exit/identity ──┤
   knet ── socket create ──┤        ┌──────────────────────────┐
   kbinder ── txn secctx ──┼───────▶│  kselinux 公共 API (lib.rs) │
                           │        └────────────┬─────────────┘
   selinuxfs VFS 投影 ─────┘                     │ 单一 Mutex<State>
                                                 ▼
        ┌───────────┬───────────┬───────────┬──────────────┐
        │ sid.rs    │ context.rs│ policy.rs │ selinuxfs.rs │
        │ SidTable  │ 上下文表   │ 策略模型   │ 节点/事务     │
        └───────────┴───────────┴─────▲─────┴──────────────┘
                                      │ 构建
                                 cil.rs（CIL 解析）
```

`policy.rs`/`cil.rs`/`sid.rs`/`context.rs` 为纯 alloc 逻辑（无内核 crate、无锁），
可独立验证；`lib.rs` 持有全局状态并暴露 API；`selinuxfs.rs` 是数据面。

## 调用约束 / 执行上下文

- 公共 API 在**任务上下文**（syscall 路径）调用，需要当前进程线程提供 PID/TID。
- `state()` 取 sleeping `Mutex`，**不可在 IRQ/softirq 上下文调用**，不可在持有
  spinlock/IRQ-disable/preempt-disable guard 时调用。
- `cil::parse_cil` 与 `policy` 查询是纯函数，可在任意上下文运行（不取全局锁）。
- 早期 boot：全局 `Lazy<Selinux>` 首次访问时初始化；策略未加载前为空策略，
  canonical 仅检查 `user:role:type:level` 形状。
- 不依赖 CPU-local 状态或平台初始化。status page 的 mmap 由本 crate 提供真实页
  承载（`vfs.rs` 的 `STATUS_PAGE`，对齐 Linux `sel_make_status_page`）：懒分配一个
  内核生命周期单例页，内核经 kernel VA 写 status 更新，用户态经 `map_physical_owned`
  只读映射同一物理页。拒 mmap（ENODEV）会迫使 libselinux 走 `NETLINK_SELINUX` 回退
  并 abort servicemanager，故主路径必须可 mmap。

## 状态机

进程上下文：`current`/`prev`（pre-exec）。exec 转换：

```text
exec_transition(pid, tid, file_ctx):
  cur ← process.current
  若 thread.exec ≠ none:  new ← thread.exec; 清 thread.exec
  否则:                   new ← compute_create(cur, file_ctx, process) 或 cur
  process.prev ← cur; process.current ← new
  清 thread.fscreate/keycreate/sockcreate
```

策略加载：`load_policy(texts)` → 替换缓存策略、清 pending bools、policyload+1、
 republish status page。`clear_policy`/selinuxfs `load` 写 → 丢弃缓存。

## 算法流程

- **CIL 解析**（`cil.rs`）：paren-match 提取所需语句（跳过 allow 等）；一遍收集
  common/class/classorder/type/alias/role/user/bool/sid/cap/transition；按
  classorder 建 class（自身 perm 接在 common 之后）；按 sidorder 建初始 SID；
  属性集惰性求值（`and/or/xor/not/all`，memo 防环）；构建 transition 与 role 授权。
- **canonical**：拆 `user:role:type:level`，校验形状与 MLS level，解析别名，
  `s0-s0` 缩为 `s0`；空策略只查形状。
- **compute_create**：process/socket 类保留创建者 role/type/level（除非 transition）；
  其它对象取 `object_r` + 父 type + 创建者 low level；named transition 优先。
- **selinuxfs 事务**：`context`→canonical；`access`→全允许；`create`→compute_create；
  `member`/`relabel`→canonical；`user`→"0"。

## 并发模型

- 单一 `Mutex<State>` 保护 sids/policy/contexts/bools/policyload/seq/status。
- `enforcing` 为 `AtomicBool`，允许无锁读；status page 更新在状态锁内按 seqlock
  发布（奇数序列表示变更中，偶数最后写入），并经 `status_page_sync` 镜像进共享页。
- status page 另由 `STATUS_PAGE: Mutex<Option<StatusPage>>` 保护（懒分配单例）。
  锁序 **personality → page**：`update_status` 持状态锁时仅取页锁做 memcpy；
  `StatusFile::mmap` 先在状态锁内取 `status_snapshot` 再释放，然后才取页锁分配/种子，
  避免反向嵌套。页分配（`alloc_pages`）只在 mmap 路径、不持状态锁时进行。
- 计算（canonical/compute_create/transact）先克隆 `Arc<Policy>` 快照再释放锁，
  避免持锁做解析/分配。
- bring-up 阶段上下文用 PID/TID 侧表；生产集成应把 `ProcSec`/`ThreadSec` 嵌入
  cred/task（见 `WIRING.md` 与已知限制）。

## 设计决策

1. **permissive 先行**：不建模 allow/neverallow，只建 labeling/transition 数据面。
2. **clean-room + Apache-2.0 参考**：不抄 GPL Linux SELinux；参考 zeroemu 行为。
3. **纯逻辑与状态分离**：policy/cil/sid/context 纯 alloc，可独立测试；lib.rs 持锁。
4. **单锁 + 快照**：避免多锁锁序；计算前克隆策略快照释放锁。
5. **CIL 容错解析**：文本来自镜像（部分可信）， malformed 语句跳过而非 panic。
6. **侧表 bring-up**：上下文暂存 crate 侧表，集成阶段迁移到 cred/task。

## Drop / 资源释放

- `State` 随全局 `Lazy` 永驻；`exit_process`/`exit_thread` 由集成 hook 调用以清除
  侧表条目，避免 PID/TID 复用别名旧标签。
- `Arc<Policy>` 快照在计算结束后释放；`load_policy` 替换旧策略。
- `SidTable` 只增不减（SID 稳定）；进程退出不回收 SID（与 Linux 一致，SID 是
  全局内化标识）。
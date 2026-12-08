# Binder spike — 下一步实施计划

> 状态：T1–T3 已完成（crate 骨架 + UAPI + 设备节点/version/context-manager），T4 起待实施。
> 对应 `GAPS.md` §9 步骤 3，P0 工作包。
> 参考：[zeroemu](https://github.com/zeroemu/zeroemu) `src/kernel/binder.rs` +
> `guest/binder*.c` @ `752b8ca9e812dd38c002967b672125c1bdfa77f3`（Apache-2.0）。
> 脚手架：`vendor/aosp-rs/binder.rs`（wire ABI 常量与结构）。

## 1. 目标与范围

**Spike 目标**：在 X-Kernel 中实现一个最小 Binder 驱动，使其

1. 通过 zeroemu `guest/binder*.c` 的裸协议回归测试（改造成 X-Kernel guest 测试）；
2. 让 Android 的 `servicemanager` 注册 context manager 并响应 `service list` / `service check`；
3. 为后续 `zygote` / `system_server` 提供可用的 IPC 底座。

**不在 spike 范围**（留到后续）：`BINDER_FREEZE`、oneway spam detection、
transaction reports、netlink 报告、完整 binderfs 动态实例、SELinux enforcing
下的 `BR_TRANSACTION_SEC_CTX` 权限检查。先做 permissive / 无 SELinux 路径。

## 2. zeroemu 参考结构分析

zeroemu `binder.rs` 的关键设计（可直接借鉴逻辑，必须重写宿主接口）：

| 概念 | zeroemu 实现 | X-Kernel 对应 |
|---|---|---|
| 全局状态 | `World`  behind 一把 `Mutex`，`Guard` 包装 | `kbinder::World` + `ksync` mutex；锁序 binder → address spaces → fd tables |
| 进程 | `BProc`：context manager flag、threads、nodes、refs、arena | 接 `kprocess::Process`，退出钩子触发 death notification |
| 线程 | `BThread`：looper flags、`Work` 队列、`Pending` wake | 接 `ktask::Task`，waitqueue/poll 集成 |
| 节点/引用 | `Node`/`Ref`：internal/external strong/weak 计数 | 独立所有权对象，`Arc`/`Weak` 防环 |
| 事务 | `Txn`：from/to proc/thread、code、flags、buffer | 生命周期由 buffer + node/ref 引用持有 |
| 缓冲区 | `Alloc`：per-process mmap arena，one-copy | 接 `memspace` VMA + `kuaccess`；fork/exit 语义必须对齐 |
| 命令循环 | `Work` enum（BC/BR），`push`/`defer`/`note` | 每线程 read/write 队列，ioctl 内逐条消费 |
| 唤醒 | `wake_thread`/`wake_proc`/`wake_all` | 接 `ktask` wake + `kfd` poll/epoll |
| 设备 | `DEVICES = [binder 0xa36, hwbinder 0xa37, vndbinder 0xa38]` | devfs misc 节点；后续 binderfs |
| 休眠 | `Guard::sleep` 释放锁等待 Condvar | X-Kernel waitqueue；IRQ 上下文不得持锁睡眠 |

**锁序**（zeroemu 注释明确）：`binder → address spaces → fd tables`。
X-Kernel 必须审计与 `memspace`/`kfd`/`kprocess` 的现有锁序，避免反转。

## 3. 候选 crate 布局

新 crate `aosp/kbinder`（Android 子系统），遵守 AGENTS 所有权边界。
**已创建**：`aosp/kbinder/`（`Cargo.toml`、`Kconfig`、`src/lib.rs`、`src/uapi.rs`、
`docs/design.md`、`docs/security.md`），并接入 root `Cargo.toml` workspace、
root `Kconfig`（`source "aosp/Kconfig"`）与 `api/kfeat`（`aosp_binder = ["dep:kbinder"]`）。

```text
aosp/kbinder/
├── Cargo.toml
├── Kconfig                 # KFEAT_AOSP_BINDER / KFEAT_AOSP_BINDERFS
├── docs/
│   ├── design.md
│   └── security.md
├── src/
│   ├── lib.rs              # World, 锁, 设备注册
│   ├── uapi.rs             # ioctl/BC/BR/flat_binder_object wire ABI（从脚手架移入）
│   ├── proc.rs             # BProc, arena, context manager
│   ├── thread.rs           # BThread, looper, Work 队列, read/write
│   ├── node.rs             # Node/Ref 计数, death notification
│   ├── transaction.rs      # Txn 生命周期, SG, fd 翻译
│   ├── alloc.rs            # one-copy buffer arena（接 memspace）
│   ├── ioctl.rs            # BINDER_WRITE_READ 等 dispatch
│   └── device.rs           # devfs misc 节点 / binderfs adapter
└── ut-tests/
    └── ...                 # 内核内单元测试
```

guest 裸协议测试放在 `uapps/binder-raw-test/` 或 Starry Test Harness case，
移植 zeroemu `guest/binder.c` / `binder_refs.c` / `binder_nested.c` / `binder_unwind.c`。

**依赖边界**：`kbinder` 依赖 `kvfs`/`kfd`/`kprocess`/`ktask`/`memspace`/`kuaccess`/`ksync`；
不拥有进程/fd/MM 状态，只消费其已验证边界。不做 catch-all。

## 4. X-Kernel 集成点

| 集成点 | 现有 crate | 需要做什么 |
|---|---|---|
| 设备节点 | `fs/filesystems/devfs` | 注册 misc major 10, minor 0xa36/0xa37/0xa38；`DeviceFileOps` adapter |
| ioctl dispatch | `core/ksyscall` | `sys_ioctl` 路由到 kbinder；UAPI 校验在边界 |
| mmap arena | `mm/memspace` | per-process VMA，one-copy 页分配，fork/exit 语义 |
| 用户内存访问 | `core/kuaccess` | 读 BC 命令/写 BR 命令，transaction buffer 拷贝 |
| fd 传递 | `process/kfd` | `TYPE_FD`/`TYPE_FDA` 翻译并安装到目标进程（复用 SCM_RIGHTS 路径） |
| 进程退出 | `process/kprocess` | 退出钩子：释放 nodes/refs，发 `BR_DEAD_BINDER`/`BR_DEAD_REPLY` |
| 线程唤醒/PI | `task/ktask`/`task/ksched` | looper wakeup，Binder 优先级继承 |
| poll/epoll | `process/kfd`/`fs/kvfs` | binder fd 可读/可写事件 |
| 锁/等待 | `sync/ksync`/`task/kwait` | World mutex + per-thread waitqueue |
| SELinux ctx | 未来 `security/kselinux` | `BR_TRANSACTION_SEC_CTX`；spike 阶段用 `SECCTX_UNLABELED` |

## 5. 测试计划（移植 zeroemu 裸协议测试）

### 5.1 `guest/binder.c` — 基本协议

- [ ] open `/dev/binder`，`BINDER_VERSION` 返回 8
- [ ] `BINDER_SET_CONTEXT_MGR` 成功
- [ ] `BR_TRANSACTION` 携带 code / sender pid / data_size / offsets_size
- [ ] transaction data 正确拷贝（"ping"）
- [ ] 子进程 binder 在接收端变为 `TYPE_HANDLE`
- [ ] `TYPE_FD` 翻译到接收进程，可 write（"via binder fd"）
- [ ] one-way transaction 投递（`TF_ONE_WAY`，"async"/"again"）
- [ ] 管道收到通过 binder fd 写入的数据
- [ ] `BR_REPLY` + one-way completion + `BR_ACQUIRE` 顺序
- [ ] sync call 的 `BR_TRANSACTION_COMPLETE` 与 reply 在同一次 read
- [ ] 子进程退出触发 death notification（cookie 0xdead）

### 5.2 `guest/binder_refs.c` — 引用计数与死亡

- [ ] owner 听到 `BR_INCREFS`/`BR_ACQUIRE`
- [ ] buffer 持有期间无 `BR_RELEASE`
- [ ] 进程死亡释放所持引用：`BR_RELEASE` → `BR_DECREFS`
- [ ] 已释放 handle 调用返回 `BR_DEAD_REPLY`
- [ ] close 唤醒阻塞在 binder read 的线程
- [ ] weak handle 不可调用（`BR_DEAD_REPLY`）
- [ ] weak handle owner 在 `BR_RELEASE` 后不再听到 `BR_ACQUIRE`
- [ ] 非法 object offset 使调用失败
- [ ] 进程不能调用自己（`BR_FAILED_REPLY`）
- [ ] death notification 与 `BC_DEAD_BINDER_DONE` 顺序
- [ ] obituary 单独在一次 read，后续 call 在下一次

### 5.3 `guest/binder_nested.c` — 嵌套调用

- [ ] manager 处理 A 的 call（code 1）
- [ ] mid-transaction 线程不被投递 nested `BR_TRANSACTION`（Linux 行为）
- [ ] 每个 caller 得到自己的 reply（4 bytes / 8 bytes）

### 5.4 `guest/binder_unwind.c` — 调用链展开与 PI

- [ ] server 注册，`BR_TRANSACTION_COMPLETE`
- [ ] X 的 callback 到达调用 X 的线程
- [ ] X 死亡：callback 内的 call 得到自己的 reply，随后 `BR_DEAD_REPLY`
- [ ] 线程栈清理后可继续调用
- [ ] 链式 callback 到达链头线程
- [ ] 链展开到 reply
- [ ] handler 继承 caller 更高优先级，不继承更低优先级（PI）

## 6. 验收标准

1. 上述裸协议测试全部通过（X-Kernel guest 测试，AArch64 QEMU）。
2. `servicemanager` 能注册 context manager，`service list` / `service check` 可用。
3. 无死锁：锁序审计通过，stress 下无 hang。
4. 进程退出后无泄漏：node/ref/buffer 计数归零，death notification 恰好一次。
5. `make clippy` / `make unittest UNITTEST_CRATE=kbinder` 通过。
6. crate-local `docs/design.md` / `docs/security.md` 完成。

## 7. 任务分解

| # | 任务 | 产出 | 依赖 |
|---|---|---|---|
| T1 | 创建 `aosp/kbinder` crate 骨架 + Kconfig + docs | ✅ 已完成：crate/Kconfig/docs 就绪，接入 workspace 与 `kfeat/aosp_binder` | — |
| T2 | 移入 UAPI（`uapi.rs`），wire 结构 layout 断言 | ✅ 已完成：ioctl/BC/BR 常量与结构 + size/align 断言 | T1 |
| T3 | devfs misc 节点 + open/release + `BINDER_VERSION`/`SET_CONTEXT_MGR` | ✅ 已完成：`/dev/binder,hwbinder,vndbinder` 注册，version=8，context-manager CAS | T2, devfs |
| T4 | World/锁 + BProc/BThread 骨架 + `BINDER_WRITE_READ` 空循环 | ioctl 不崩 | T3 |
| T5 | mmap arena（`set_area`）+ one-copy buffer 分配 | `Alloc` 接 memspace | T4, memspace |
| T6 | transaction 发送/接收 + `BC_TRANSACTION`/`BR_TRANSACTION`/`BR_REPLY` | 基本 ping 通 | T5, kuaccess |
| T7 | flat_binder_object 翻译：binder→handle、fd 传递 | `TYPE_BINDER`/`TYPE_FD` | T6, kfd |
| T8 | node/ref 计数 + `BR_INCREFS`/`ACQUIRE`/`RELEASE`/`DECREFS` | 引用协议 | T7 |
| T9 | 进程退出钩子 + death notification + `BR_DEAD_REPLY`/`BR_DEAD_BINDER` | 死亡协议 | T8, kprocess |
| T10 | looper 协议 + `BR_SPAWN_LOOPER` + PI + poll/epoll | 线程池 | T9, ktask/ksched |
| T11 | 移植 guest 裸协议测试，逐项通过 | 回归测试 | T6–T10 |
| T12 | servicemanager 集成验证 | `service list` 可用 | T11 |
| T13 | binderfs + `binder-control`（后续） | 动态实例 | T12 |
| T14 | freeze / spam detection / extended error（后续） | 完整协议 | T13 |

Spike 完成到 T12；T13/T14 是后续工作包。

## 8. Kconfig / 构建

```kconfig
config KFEAT_AOSP_BINDER
    bool "Android Binder IPC driver"
    depends on KFEAT_FS
    default n
    help
      Android Binder IPC (/dev/binder, /dev/hwbinder, /dev/vndbinder).

config KFEAT_AOSP_BINDERFS
    bool "Binder filesystem (binderfs)"
    depends on KFEAT_AOSP_BINDER
    default n
```

验证命令（遵守 build-workflow skill）：

```bash
cp platforms/kplat-aarch64/qemu_defconfig .config
make defconfig
# 启用 KFEAT_AOSP_BINDER 后：
make build
make clippy
make unittest UNITTEST_CRATE=kbinder
make run            # guest 裸协议测试
```

## 9. 风险与开放问题

- **one-copy arena 与 fork/exit**：Binder mmap arena 在 fork 后是否共享？
  Linux 行为需确认；X-Kernel `memspace` 的 VMA 复制语义必须对齐。
- **锁序反转**：binder → memspace → kfd 与现有 syscall 路径可能冲突；
  需要全局锁序审计，必要时用 prepare/commit 或 generation revalidate。
- **PI 与 EEVDF**：X-Kernel 调度器是 EEVDF，Binder PI 需要 `ksched` 支持
  临时优先级提升；zeroemu 用 host 优先级近似，X-Kernel 必须真做。
- **IRQ 上下文**：World mutex 不得在 IRQ 上下文持有；唤醒路径需 softirq/worker。
- **fd 传递生命周期**：安装到目标进程 fd table 的时机与事务完成/失败回滚。
- **SELinux**：spike 用 unlabeled context；enforcing 需要 `kselinux` 就绪。
- **binderfs vs 静态节点**：spike 可先用静态 misc 节点；Android init 可能
  期望 binderfs，需验证。若必须 binderfs，T13 提前。

## 10. 参考

- zeroemu binder: <https://github.com/zeroemu/zeroemu/blob/752b8ca9e812dd38c002967b672125c1bdfa77f3/src/kernel/binder.rs>
- zeroemu guest tests: `guest/binder.c`, `guest/binder_refs.c`,
  `guest/binder_nested.c`, `guest/binder_unwind.c`
- Linux UAPI: `include/uapi/linux/android/binder.h`（GPL-2.0 WITH Linux-syscall-note，
  常量/ABI 可参考，代码不可抄入 Apache-2.0 镜像）
- 上游 Linux Rust Binder：`drivers/android`（GPL-2.0-only，仅行为参考）
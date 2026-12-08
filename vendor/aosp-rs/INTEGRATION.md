# AOSP M1 集成清单（parent 统一接线 / 验证）

各 agent 已交付 crate-local 实现 + WIRING.md。本文件汇总集成阶段必须做的接线、
provider 缺口和验证顺序。共享文件（root Cargo.toml/Kconfig、api/kfeat、
aosp/Kconfig、fs/Kconfig、mm/Kconfig）由 parent 统一改，agent 不碰。

## 1. 已完成的 central 接线

| crate | workspace | Kconfig | kfeat feature | 备注 |
|---|---|---|---|---|
| aosp/kbinder | ✅ | ✅ KFEAT_AOSP_BINDER | aosp_binder | devfs/aosp-binder 已接 |
| aosp/kproperties | ✅ | ✅ KFEAT_AOSP_PROPERTIES | aosp_properties | 节点/socket/futex 待接 |
| aosp/kashmem | ✅ | ✅ KFEAT_AOSP_ASHMEM | aosp_ashmem | devfs/aosp-ashmem 已接；mmap hook 待补 |
| aosp/klogd | ✅ | ✅ KFEAT_AOSP_LOGD | aosp_logd | boot start() 调用点待接 |
| mm/kpsi | ✅ | ✅ KFEAT_PSI | psi | procfs/psi 已接；stall/tick/reclaim 待接 |
| fs/filesystems/kerofs | ✅ | ✅ KFEAT_FS_EROFS | fs_erofs | super/APEX→VFS loop 适配器待补 |
| aosp/kselinux | ✅ | ✅ KFEAT_AOSP_SELINUX | aosp_selinux | permissive 数据面就绪；LSM hooks/selinuxfs 投影待接 |

## 2. Provider 缺口（关键路径，按优先级）

### P0 — Binder 跨进程能力（libbinder 0/1）
- [ ] **kfd 跨进程 fd 安装**（kbinder WIRING §1.2）：从 `Arc<Process>` 暴露进程级
      fd 表访问；`install_fd_in_process / lookup_fd_in_process / close_fd_in_process`。
      复用 SCM_RIGHTS 所有权；ESRCH/EMFILE/EBADF；fd 表锁在 World 之后；失败回滚。
      当前 TYPE_FD/TYPE_FDA 优雅失败。
- [ ] **arena VMA**（kbinder WIRING §2.1，core-ABI agent 接 posix/mm）：
      `binder_arena_mmap/unmap`，用户只读/内核可写匿名 VMA，`VmInheritance::DontCopy`，
      size<=4MiB，exit 恰好一次释放。memspace 现有 API 已够（无需新增）。
- [ ] **Binder clippy unwrap**：core.rs 21 处 + device.rs 1 处 invariant-guarded
      `.unwrap()`，需逐处 CG-021 `#[expect(clippy::unwrap_used, reason=...)]`
      或改 fallible 访问器。`make clippy` 会定位。

### P1 — 用户态 bring-up
- [ ] **properties 接线**：/dev/__properties__ tmpfs + FileStore::file() 只读 mmap；
      /dev/socket/property_service AF_UNIX；kfutex WakeHook（Shared FutexKey，
      writer 锁内 wake，不得反取 kproperties 锁）；init boot apply_lines(build.prop)。
- [ ] **klogd start()**：boot 后期 fs/net 就绪调 `klogd::service::start()`，gate aosp_logd。
      编译风险：service.rs 的 IoBufMut/Write、Socket Send+Sync、enum_dispatch inherent。
- [ ] **ashmem mmap hook**：kvfs/filemap 加“设备 fd 映射 backing 文件”hook
      （MmapMapper::map_backing_file 等价），AshmemDevice::mmap 用 region.backing()。
- [ ] **SELinux LSM hooks**：kvfs xattr/namei/inode、kprocess exec/cred、knet socket、
      kbinder txn secctx。先 permissive。
- [ ] **PSI stall/tick/reclaim**：schedule/fault/reclaim 调 record_stall（some/full）；
      2s worker 调 account::update；ReclaimProvider（pagecache 缺公开 shrink API，需新增）。
- [ ] **EROFS super/APEX→VFS**：loop/dm-linear 适配器把 ErofsDevice extent map 转
      block::BlockDevice（fs_boot/fs/block）。raw EROFS 可直接 mount -t erofs。

### P2 — 性能/完整协议
- [ ] Binder PI（ksched set_priority_inheritance/restore，cap RT，EEVDF boost）。
- [ ] Binder SG（TYPE_PTR/BC_TRANSACTION_SG）。
- [ ] Binder bulk user copy（kuaccess 批量，替换逐字节）。
- [ ] Binder guest 裸协议测试（uapps/binder-raw-test 或 harness，移植 zeroemu guest/binder*.c）。
- [ ] klogd SO_PASSCRED + 与真实 logd 共存。
- [ ] properties 多 context/serial 文件映射（当前单区）。

## 3. 验证顺序

1. 等 SELinux / core-ABI agent 落盘 → central 接线补齐。
2. `.config` 启用全部新 KFEAT（AOSP_BINDER/PROPERTIES/ASHMEM/LOGD/PSI/FS_EROFS/SELINUX）。
3. `make defconfig && make build` → 修编译错误（klogd socket、Binder 类型级、kerofs kvfs adapter）。
4. `make clippy` → 修 Binder unwrap / 其它 lint。
5. `make unittest UNITTEST_CRATE=kbinder,kproperties,kashmem,klogd,kpsi,kerofs,kselinux,kprocess`。
6. `make dylint`（pinned 6.0.4 已装）。
7. 接 P0 provider（kfd 跨进程 / arena）→ 重跑 build/unittest。
8. Cuttlefish-on-QEMU 测试床：官方 kernel 基线 → 换 X-Kernel → adb shell/service list。

### 当前验证状态

- `make build` / `make clippy` / `make dylint`（6.0.4）：✅ 全绿（aarch64 + x86_64）。
- `make unittest`（28 crate）：✅ **2590 passed, 0 failed, 1 ignored**。
- **Guest binder 裸协议回归 ✅ ALL PASSED 65/65**（basic 12/refs 21/nested 4/unwind 28）。K1/K2 RESOLVED（signal-zap killable wait + per-fd flush；EEVDF PI boost）。
- SELinux enforcing 拒绝真接入 kvfs permission/xattr（EACCES）+ inode label 发布/驱逐清缓存 + MAY_*→policy 位翻译修复；默认 permissive。
- CI/harness：scripts/android/ci-guest-binder-regression.sh + uapps/binder-raw-test/harness kit + docs/android/ci.md；flaky ktask 测试改 serial。
- Cuttlefish 实跑本机不可行（x86_64 host 无 arm64 KVM）；TCG guest 即关键验证，已完成。
- 剩余：per-cgroup full population、真 LRU、vDSO shared-clock 快路径、SELinux subject 真实 tgid（ProcSec/ThreadSec 嵌 cred/task）、inode label (sb,ino) 键控、compute_create 写回、dontaudit/MLS、Cuttlefish arm64 host 实跑。

## 4. 风险

- Binder core.rs 未编译，类型级错误需 build 暴露（VirtAddr::from、static_lock const、
  private_data_get 签名已核对但未经编译）。
- klogd service.rs socket 层语义编译风险最高。
- kerofs kvfs adapter trait bound 需编译确认。
- PSI 无 stall hook 前 totals=0，trigger 不触发（proxy 代用）。
- ashmem mmap 未接前不能共享页（fd 传递可，mmap 不可）。
- SELinux hook 面是架构工作，permissive 先跑通。

## 5. Android boot 最终状态（G43，详见 docs/android/xkernel-boot-gap.md §91）

- **启动链全通**：kernel→init（first/second stage）→dm-verity/AVB→SwitchRoot→
  SELinux（permissive）→property→APEX→zygote→surfaceflinger+bootanim（渲染）→
  system_server→PMS。70+ 内核 gap 闭环。
- **G43 Nterp SIGSEGV 消除 + graphics 兼顾**：精化 `retryable_fault_continues`
  （仅 WRITE fault + SS_ONSTACK handler nested fault 总 retry，READ fault 正常
  signal tail）→ Nterp segv=0 且 bootanim present work。blanket 总 retry 曾回归
  graphics（pipe present READ fault 被强制 retry），精化 WRITE-only 兼顾。
  无需 ART rebuild（§90 旧结论 superseded）。
- **内核 fix 全落**：COW try_finish Retry、Interrupted admission（VM_FAULT_RETRY）、
  nested fault handler context、pagecache always-wake clear_bit_and_wake（stranded=0）、
  blocking msgrcv、ptrace+waitpid ptrace-child（crash_dump64 attach）。
- **.config 回归修复**：plain qemu_defconfig 曾覆盖丢失全部 KFEAT_AOSP_*→init
  selinuxfs "No such device" reboot loop；已恢复 6 AOSP+EROFS+PSI+MEMTRACE+
  SNAPSHOT+SYMTAB=y。
- **virtio doorbell posted-write read-back flush root-cause fix（§91.10）**：
  `notify_device` doorbell write 后 read-back（Mmio read_volatile / Io inb /
  config_generation read）flush posted write→host 立即 sees doorbell→处理 bio。
  闭 cross-CPU store→doorbell ordering gap。clean probe（无 g42blk）guest 1098s
  segv=0 wd=0 BLKSTALL=0 无 freeze（远超 pre-fix 204–466s freeze）。always-on
  one-shot BLKSTALL + BLKIDLE heartbeat 永久化（非 g42blk gated）。
- **剩余 blocker = virtio bio completion stall（间歇，post-doorbell-flush，§91.10）**：
  system_server exit9 = **Watchdog kill**（`*** WATCHDOG KILLING SYSTEM PROCESS`
  在 logcat；kernel console 见 `zygote received signal 9` cascade）。g54-oneshot
  snapshot @151s 块链：system_server main（nr=250）`kfutex::table::wait`→sys_futex
  （PermissionPolicyService CompletableFuture.get→Unsafe.park）；package-parsing
  workers（×4）BlockedKillable `folio::wait_for_bit`→`lock_killable`→
  `wait_for_read_in`；**folio lock holder kext4-readin worker state=Ready 卡 virtio
  blk request submission**（VirtIoBlkDev/PciTransport block queue→submit_bio→
  read_sectors→GPT/loop/dm-linear），FolioRead token 持 folio LOCKED bit 不释放。
  BLKDIAG vda inflight=2–3 used_pending=true（stuck bio completion 未 drain）。
  read-back flush 减 hard freeze 但未消除间歇 completion stall。域：
  drivers/devices/virtio/blk + vendor/kvirtiodrivers（virtio-blk agent）。
- **keystore2 非 blocker（§91.9/§91.10 误诊纠正）**：`Waited one second for
  IKeystoreService` 仅 early transient；`Keymaster device ready` + `vdc keymaster
  earlyBootEnded` **exited status 0** = IKeystoreService 已注册功能正常。binder
  delivery/wake/looper 审计 sound（binderdeliver DELIVER/TARGET_REPLY/REPLY_DELIVER
  正常）。ErrorCode -68 是 KeyMint AIDL probe transient（emulator legacy
  keymaster@4.1 正常）。keystore2 不注册曾是 Stall 1 virtio bio stall 下游症状。
- **Heisenbug 量化**：late snapat（=45）memtrace monitor 持续 overhead→85s early
  freeze；early snapat（=8/15）fire 后 monitor 停→clean-like 进展；g57cap=1+g57all=1
  →9s freeze；g42blk=1 alone→2395s。clean freeze 栈需 early-fire snapshot。
- **次要 gap（procfs）**：`/proc/<pid>/task/<tid>/wchan` 缺失阻 debuggerd 栈收集
  （tombstone/ANR），非 boot blocker。
- boot_completed 历史曾达（§63.3 962s bc=1）；当前 gated by virtio bio completion
  stall（间歇）。Nterp segv=0 + graphics bootanim 兼顾确证。capture 工具就绪
  （cap-monitor.sh adb screencap / capture-frame.py console screenrecord），virtio
  completion stall 全闭后截帧 Launcher。
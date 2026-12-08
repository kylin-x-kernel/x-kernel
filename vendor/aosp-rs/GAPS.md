# 需要补多少东西（以 zeroemu 为参照）

> 状态：分析 / 脚手架。本目录不是 workspace 成员，不编译进内核。
> 参考 commit：[zeroemu](https://github.com/zeroemu/zeroemu)
> `752b8ca9e812dd38c002967b672125c1bdfa77f3`（2026-11-28，v0.5.1 developer preview，Apache-2.0）。

## 1. 背景与目标

X-Kernel 已能跑 systemd + glibc、Docker hello-world、Chromium/niri/Xorg，说明
进程、VFS、epoll、mount namespace、DRM、virtio 底座不错。但 AOSP 对内核有一整套
超出普通 POSIX/Linux ABI 的契约：Binder、SELinux、Android 启动链、property
service、logd、PSI/lmkd、ART 的 userfaultfd、vDSO、EROFS/super/APEX 镜像、
gfxstream 图形、FUSE/shared storage、TUN/netd 等。

目标分层：

- **M1**：Cuttlefish 换 X-Kernel 后到 `adb shell` / `servicemanager` / `logcat`。
- **M2**：到 home screen / 基本可用（SurfaceFlinger、input、软件 GPU）。
- **M3**：SELinux enforcing、netd/netns、audio、suspend、CTS 子集。
- **M4**：真机 / GMS（GKI/KMI、GPU/modem/camera/vendor HAL），另一个数量级。

本文以 zeroemu 为参照，估算 M1/M2 需要补的工作包和量级。

## 2. 为什么 zeroemu 是最佳参考

zeroemu 不是传统内核，而是在 macOS Hypervisor.framework 上实现的 “Linux
personality”：**没有 guest Linux kernel**，Android 16 QPR2 的 system image 直接
跑在 host CPU 上，syscall/fault 通过 VM exit 交给 Rust 实现的 Linux ABI。它已经
把 Pixel launcher / Chrome / Play Store 跑到桌面，并实现了我们列出的绝大多数
Android 缺口：

- `src/kernel/binder.rs`（89KB，protocol 8、SG、freeze、death notification、fd 传递、looper）
- `src/kernel/selinux.rs` + `selinux/policy.rs`（60KB，permissive + CIL 解析）
- `src/kernel/properties.rs`（14KB，bionic prop_area trie + property service）
- `src/kernel/logd.rs`（13KB，logdw/logdr/logd sockets）
- `src/kernel/ashmem.rs`（5KB，memfd 后端 shim）
- `src/kernel/pressure.rs`（3KB，PSI + kswapd-like reclaim）
- `src/kernel/uffd.rs`（6KB，ART CMC SIGBUS 子集）
- `src/kernel/vdso.rs`（15KB）
- `src/kernel/fuse.rs` + `guest/fuse.c`（shared storage）
- `src/image/erofs.rs`（29KB，Android 16 system 镜像）
- `src/kernel/drm/mod.rs` + `src/gpu/gfxstream.rs`（virtio-gpu + gfxstream）
- `guest/binder*.c`、`guest/selinux.c`、`guest/regress.c` 等裸协议回归测试

许可证 Apache-2.0，与 X-Kernel 兼容；`docs/INTERNALS.md` / `docs/KNOWN-GAPS.md`
就是一份现成的 Android ABI 缺口清单。**上游 Linux Rust Binder 是 GPL-2.0-only，
不能进发布镜像；zeroemu 是更合适的 clean-room 级参考。**

注意 zeroemu 自身也是 developer preview：SELinux permissive、网络无 packets、
单镜像测试、Apple Silicon only。它证明 ABI 可行，不是生产 Android 内核。

## 3. X-Kernel 当前底座（已有，不需要重补）

| 领域 | 现状 |
|---|---|
| Linux syscall/POSIX | 较强，systemd/glibc/Docker 已验证 |
| 进程/内存 | fork/exec/mmap/futex/seccomp/capability/clone3/pidfd 有 |
| VFS/文件系统 | ext4、tmpfs/memfs、procfs、sysfs、devfs、devpts、loop、memfd 有 |
| namespace/cgroup | mount/pid/user/uts/ipc/cgroup 有；memcg 有；netns 偏单实例 |
| 图形 | DRM/KMS、virtio-gpu 2D/3D、dma-buf、dma-heap、sync_file 有 |
| 设备 | virtio blk/net/gpu/input/console/vsock/snd(driver) 有 |
| 虚拟化 | `/dev/kvm` + lkvm 有 |

缺的是 **Android 专用 ABI 层**，不是通用 Linux 底座。

## 4. 工作包清单（以 zeroemu 为参照）

LOC 是粗估：按 zeroemu 对应文件体量折算，并扣除 X-Kernel 已有部分。
“参考”列给出 zeroemu 文件（Apache-2.0，可借鉴/改编，保留 NOTICE）。

| 工作包 | X-Kernel 现状 | zeroemu 参考 | 粗估新增 LOC | 优先级 |
|---|---|---|---|---|
| Binder + binderfs | 无 | `src/kernel/binder.rs` 89KB + `guest/binder*.c` 51KB | 3–5k | **P0** |
| SELinux（permissive→enforcing） | 无 LSM hooks | `selinux.rs`+`policy.rs` 60KB | 2–4k permissive；enforcing 再 +3–5k | **P0/P1** |
| property service / prop_area | 无 | `properties.rs` 14KB | 0.4–0.8k | **P0** |
| ashmem shim（memfd 后端） | 无 | `ashmem.rs` 5KB | 0.2–0.5k | P1 |
| logd sockets | 无 | `logd.rs` 13KB | 0.3–0.6k | P1 |
| PSI + reclaim（lmkd） | memcg 有，PSI/reclaim 无 | `pressure.rs` 3KB | 0.5–1.5k | P1 |
| userfaultfd（ART CMC SIGBUS） | dummy fd | `uffd.rs` 6KB | 0.2–0.5k | P1 |
| vDSO / auxv / HWCAP | 弱 | `vdso.rs` 15KB | 0.5–1k | P1 |
| EROFS + super/LP/APEX 镜像 | 无 EROFS | `image/erofs.rs` 29KB | 1–2k | P1 |
| 启动链裁剪（dm-verity/dm-linear/fscrypt/AVB） | 无 | zeroemu 直接裁剪，无完整参考 | 3–6k | P1/P2 |
| seccomp USER_NOTIF/TRACE、rseq、membarrier | 部分/缺 | `guest/regress.c` 等 | 0.5–1k | P1 |
| adb over vsock | vsock 有 | `adb.rs` 6KB | 0.2–0.5k | P1 |
| virtio-gpu gfxstream / host-visible blob | 只支持 guest blob，capset 只 VIRGL | `drm/mod.rs` 78KB + `gfxstream.rs` 58KB | 2–4k | P2 |
| FUSE（shared storage） | 无 | `fuse.rs`+`guest/fuse.c` | 1–2k | P2 |
| TUN / VPN / netd 完整 netns | 无 TUN，netns 偏单实例 | `guest/tun.c`、`inet.rs` | 2–4k | P2 |
| eBPF Android 子集 / cgroup uclamp | 部分 | `bpf.rs` 20KB、`cgroup.rs` 27KB | 1.5–3k | P2 |
| ALSA / virtio-snd userspace ABI | driver 有，ABI 无 | 无直接参考 | 1–2k | P2 |

## 5. 量级估算

粗估，不是承诺；有没有 Android framework/HAL 经验会让估算差一倍。

- **M1：Cuttlefish 到 `adb shell`**
  新增约 **10–16k LOC**（Binder + permissive SELinux + properties + ashmem +
  logd + PSI + uffd + vDSO + EROFS/镜像 + 启动链裁剪 + seccomp/rseq + adb）。
  有 zeroemu 参考后，**约 6–12 个月，2 名内核工程师**。
  最大风险：Binder 与 X-Kernel MM/fd/scheduler 的耦合，SELinux hooks 接入面。

- **M2：到 home screen / 基本可用**
  再补 gfxstream/host blob、FUSE、TUN/netns/netd、audio、cgroup/uclamp、
  SELinux enforcing，约 **+10–16k LOC**。
  累计 **20–32k LOC，12–24 个月，3–4 人**。

- **M3：真机 / CTS / GMS**
  还要 dm-verity/fscrypt/AVB 完整、GKI/KMI、GPU/modem/camera/vendor HAL，
  **另一个数量级**，zeroemu 帮不上。

zeroemu 能降低设计/调试风险（它已踩过 Android 16 的坑），但
**std→no_std、host personality→kernel 的移植不是复制粘贴**。

## 6. 架构差异与移植注意

| 维度 | zeroemu | X-Kernel | 移植策略 |
|---|---|---|---|
| 运行环境 | macOS/Windows host，std | no_std monolithic kernel | 只搬 Android ABI 逻辑，不搬 mm/vcpus/hostio |
|  syscall 入口 | VM exit → host Rust | EL0/svc → kernel syscall dispatch | 复用状态机，重写入口/上下文 |
| 内存 | host 页表 + PhysMem | `memspace`/`kuaccess`/page fault | Binder one-copy arena 必须接 X-Kernel VMA |
| 进程/线程 | host thread + vCPU | `kprocess`/`ktask` | death notification/PI 接 X-Kernel teardown/sched |
| fd | host fd table | `kfd` | fd 传递复用 SCM_RIGHTS 路径 |
| 文件/VFS | host-backed vfs | `kvfs` | selinuxfs/procfs/property area 接 kvfs |
| 同步 | std Mutex/Condvar | `ksync`/`krtmutex`/waitqueue | 锁序和 IRQ 上下文需重新审计 |
| 图形 | gfxstream renderer lib | virtio-gpu + DRM | 先 guest_swiftshader/2D，再 gfxstream/host blob |

**可直接借鉴**：Binder BC/BR 状态机、flat_binder_object 翻译、SELinux CIL 解析、
prop_area trie/serial 协议、logd socket 协议、ashmem ioctl、PSI trigger、
uffd SIGBUS 子集、vDSO 布局、裸协议回归测试。

**必须重写**：VMA/page fault、fd 安装、进程退出钩子、调度/PI、waitqueue、
IRQ 安全、no_std 分配、与 `kvfs`/`kprocess`/`ktask` 的边界。

## 7. 许可证与 provenance

- 本目录脚手架：Apache-2.0，KylinSoft。
- zeroemu：Apache-2.0。改编其代码时保留 NOTICE/attribution；
  其 `testdata/sepolicy_mini.cil` 含 AOSP SELinux policy 声明，见 zeroemu NOTICE。
- 上游 Linux Rust Binder（`drivers/android`）：GPL-2.0-only，
  **只能做行为参考，不能编译进 Apache-2.0 发布镜像**。
- 当前未导入任何 upstream archive，`vendor/sources.toml` 暂无 aosp-rs 条目。
  实际导入/改编 zeroemu 代码时，再按 `vendor/README.md` 记录 provenance 和 SHA-256。

## 8. 候选 crate 归属（遵守 AGENTS 所有权边界）

| 脚手架 | 生产 crate | 依赖边界 |
|---|---|---|
| `binder.rs` | 新 `aosp/kbinder`（Android 子系统；不再放 `ipc/`） | kvfs/kfd/kprocess/ktask/memspace/kuaccess/ksync；不做 catch-all |
| `selinux.rs`+`policy.rs` | 新 `security/kselinux` + LSM hook 框架 | hook 接入 kvfs/kprocess/knet/kbinder；不拥有 VFS/process 状态 |
| `properties.rs` | `process/kproperties`（或 `core/kproperties`） | memfs/kvfs/kfd/kfutex；不拥有 process/VFS |
| `pressure.rs` | `mm/kpsi` + memspace/memacct reclaim | procfs adapter；不拥有 page ownership/cgroup membership |

`vendor/aosp-rs/` 只是 staging/参考区。生产代码应进入上述子系统 crate，
不要在 vendor 下长出一个 catch-all。

## 9. 路线图 / 下一步

1. **读 zeroemu 四个文件 + 两份文档**：`binder.rs`、`selinux.rs`+`policy.rs`、
   `properties.rs`、`pressure.rs`，以及 `INTERNALS.md` / `KNOWN-GAPS.md`。
2. **搭 Cuttlefish-on-QEMU 测试床**（详见 `CUTTLEFISH-TESTBED.md`）：
   [cvd2img](https://github.com/slp/cvd2img) +
   [start-avm](https://github.com/slp/start-avm) 或
   [qemu-android-arm64](https://github.com/Ccccccccvvm/qemu-android-arm64)
   的 `--vm_manager=qemu_cli` 路径。先跑官方 Linux kernel，再换 X-Kernel。
   图形先 `guest_swiftshader`，别一上来追 gfxstream。
3. **Binder spike 先行**（详见 `BINDER-SPIKE.md`）：把 zeroemu `guest/binder*.c`
   改造成 X-Kernel 裸协议回归测试，先过 context manager / transaction /
   fd passing / death notification，再接 `servicemanager`。
4. **SELinux 先 permissive**：照 zeroemu 的 selinuxfs + CIL 解析 +
   context/domain transition 做，不 enforce；enforcing 留到 M2/M3。
5. **property/ashmem/logd/PSI/uffd/vDSO 按 P1 顺序补**，每个都有 zeroemu 对应文件。
6. **启动链先裁剪**：Cuttlefish 开发模式关闭 verity/encryption/enforcing，
   先求 boot；真机完整启动链留到 M3。

## 10. 参考链接

- zeroemu: <https://github.com/zeroemu/zeroemu>
  - binder: <https://github.com/zeroemu/zeroemu/blob/main/src/kernel/binder.rs>
  - selinux: <https://github.com/zeroemu/zeroemu/blob/main/src/kernel/selinux.rs>
  - policy: <https://github.com/zeroemu/zeroemu/blob/main/src/kernel/selinux/policy.rs>
  - properties: <https://github.com/zeroemu/zeroemu/blob/main/src/kernel/properties.rs>
  - pressure: <https://github.com/zeroemu/zeroemu/blob/main/src/kernel/pressure.rs>
  - INTERNALS: <https://github.com/zeroemu/zeroemu/blob/main/docs/INTERNALS.md>
  - KNOWN-GAPS: <https://github.com/zeroemu/zeroemu/blob/main/docs/KNOWN-GAPS.md>
- Cuttlefish host: <https://github.com/google/android-cuttlefish>
- Cuttlefish on QEMU: <https://github.com/slp/start-avm>,
  <https://github.com/slp/cvd2img>,
  <https://github.com/Ccccccccvvm/qemu-android-arm64>
- gVisor (Apache-2.0, Go, KVM): <https://github.com/gvisor/gvisor>
- nixvm (MIT, Rust syscall sandbox): <https://github.com/KarpelesLab/nixvm>
- AOSP mirrors: <https://github.com/aosp-mirror/kernel_common>,
  <https://github.com/aosp-mirror/device_google_cuttlefish>,
  <https://github.com/aosp-mirror/platform_frameworks_native>,
  <https://github.com/aosp-mirror/platform_system_core>,
  <https://github.com/aosp-mirror/platform_bionic>,
  <https://github.com/aosp-mirror/platform_external_selinux>
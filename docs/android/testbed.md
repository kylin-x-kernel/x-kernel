# Cuttlefish-on-QEMU 测试床

> 状态：脚本/文档就绪（第四波），**实跑待专用 Linux host + 镜像**。
> 对应 `vendor/aosp-rs/INTEGRATION.md` §3 步骤 8、`vendor/aosp-rs/CUTTLEFISH-TESTBED.md`。
> 目标：先跑通官方 Android kernel 的 Cuttlefish 基线，再换 X-Kernel，记录第一个失败点。

本目录的脚本**只准备/启动/捕获**，不改内核源码、不默认下载、不默认构建。
所有脚本 `set -euo pipefail`、变量加引号、SPDX Apache-2.0 头。

## 1. 脚本清单

| 脚本 | 作用 |
|---|---|
| `scripts/android/fetch-cuttlefish.sh` | 从 ci.android.com 下载/校验/解压 device image zip + cvd host package；支持离线 `--img-zip/--host-tar` 与 `--dry-run` |
| `scripts/android/run-cuttlefish-qemu.sh` | `launch_cvd --vm_manager=qemu_cli --gpu_mode=guest_swiftshader` 启动基线；`--kernel-path/--initramfs-path` 换内核；`--stop` 停机 |
| `scripts/android/swap-xkernel.sh` | 定位 X-Kernel `kernel.bin` → 调 run 脚本换内核 → 捕获 console/dmesg/logcat → 生成 gap report |
| `scripts/android/run-guest-binder-tests.sh` | 非交互 QEMU guest 跑 binder-raw-test 4 suite，serial 捕获 + summary |
| `scripts/android/ci-guest-binder-regression.sh` | CI 入口：build + rootfs + 注入 + guest 回归，失败保留 serial（见 `docs/android/ci.md`） |

辅助产物：`target/android-logs/<timestamp>/`（cvd-logs、dmesg.log、logcat.log、getprop.log、gap-report.txt）。

## 2. 宿主机前提

| 项 | 要求 |
|---|---|
| 架构 | Linux ARM64（Ampere/Graviton/RPi5/Apple Silicon Linux VM）或 x86_64；guest 架构须与 host 一致 |
| 虚拟化 | `/dev/kvm` 可写；**CI 通常无嵌套虚拟化**，需本地/专用 host |
| QEMU | `qemu-system-aarch64` / `qemu-system-x86_64`，virtio-gpu/net/blk、vhost-vsock |
| 工具 | `adb`、`curl`、`unzip`、`tar`、`socat`、`libarchive-tools`；Cuttlefish host 包提供 `launch_cvd`/`stop_cvd` |
| 用户组 | `kvm`、`cvdnetwork`、`render`（Cuttlefish host 包要求） |
|  OS | **Linux only**。Cuttlefish guest 依赖 Linux-only host daemons（keymint/gatekeeper `secure_env`、`config_server`、logcat/tombstone receivers over virtconsole/vsock）；macOS plain QEMU 会 hang |

## 3. 步骤 1 — 获取镜像

从 [ci.android.com](https://ci.android.com) 选 branch → target → Artifacts，记下 build number。
**锁定一个版本**，不要同时追多个。

- ARM64 target：`aosp_cf_arm64_only_phone-userdebug`
- x86_64 target：`aosp_cf_x86_64_phone-userdebug`
- branch 建议：`aosp-android-latest-release`（稳定）或 `aosp-main`（滚动）

```bash
# 远程（需要 build number）
scripts/android/fetch-cuttlefish.sh \
  --branch aosp-android-latest-release \
  --target aosp_cf_arm64_only_phone-userdebug \
  --build-id <BUILD_ID> \
  --out ~/cuttlefish

# 离线（已手动下载）
scripts/android/fetch-cuttlefish.sh \
  --img-zip ~/Downloads/aosp_cf_arm64_only_phone-img-<BUILD_ID>.zip \
  --host-tar ~/Downloads/cvd-host_package.tar.gz \
  --out ~/cuttlefish

# 只打印 URL，不下载
scripts/android/fetch-cuttlefish.sh --build-id <BUILD_ID> --dry-run
```

远程 URL 布局：
`https://ci.android.com/builds/submitted/<branch>/<build-id>/<target>/latest/<target-去variant>-img-<build-id>.zip`
与同目录 `cvd-host_package.tar.gz`。脚本下载后 `unzip -t` / `tar -tzf` 校验再解压。

## 4. 步骤 2 — 官方 kernel 基线

```bash
scripts/android/run-cuttlefish-qemu.sh --cvd-dir ~/cuttlefish
# 默认 --vm-manager=qemu_cli --gpu-mode=guest_swiftshader --daemon
adb devices                       # 127.0.0.1:6520
adb shell getprop ro.build.version.sdk
```

验收基线：能到 `adb shell`，`getprop` 有值。记录 console / dmesg / init log 作为对照。
图形先 `guest_swiftshader`（软件渲染），**不要一上来追 gfxstream/drm_virgl**：
X-Kernel virtio-gpu 当前只支持 guest blob、capset 仅 VIRGL/VIRGL2、`HOST_VISIBLE=0`。

停机：`scripts/android/run-cuttlefish-qemu.sh --cvd-dir ~/cuttlefish --stop`。

## 5. 步骤 3 — 构建 X-Kernel

```bash
cp platforms/kplat-aarch64/qemu_defconfig .config
# 启用 AOSP feature（KFEAT_AOSP_BINDER/PROPERTIES/ASHMEM/LOGD/PSI/FS_EROFS/SELINUX）
make defconfig
make build
```

产物：`target/xkmake/kplat-aarch64/release/kernel.bin`（raw image，rust-objcopy 自 `kernel.elf`）。
`kernel.bin` 即 aarch64 boot 协议所需的 raw `Image`。x86_64 同理用对应 defconfig。

## 6. 步骤 4 — 换 X-Kernel + 捕获失败点

```bash
# 用已构建的 bundle
scripts/android/swap-xkernel.sh --cvd-dir ~/cuttlefish

# 或先构建再换
scripts/android/swap-xkernel.sh --cvd-dir ~/cuttlefish --build

# 显式指定 image / initramfs
scripts/android/swap-xkernel.sh \
  --kernel-image target/xkmake/kplat-aarch64/release/kernel.bin \
  --cvd-dir ~/cuttlefish
```

脚本流程：定位 `kernel.bin`（`--kernel-image` 优先，否则找最新 `target/xkmake/*/<profile>/kernel.bin`）
→ 调 `run-cuttlefish-qemu.sh --kernel-path` → 捕获 cvd logs + `adb dmesg/logcat/getprop`
→ grep 失败标记 → 写 `target/android-logs/<timestamp>/gap-report.txt`。

**initramfs 默认保留 Android first-stage init**（`--initramfs-path` 可覆盖）。
若 X-Kernel boot 协议与 Cuttlefish 期望不符，需适配 `--kernel_path`/`--initramfs_path`
或自定义 `boot.img`（见 §8 限制）。

## 7. 裁剪项（开发模式）

X-Kernel 当前缺 dm-verity/fscrypt/overlayfs 完整启动链，M1 需裁剪。
**具体 flag 按目标 Android 版本确认**（`launch_cvd --help` / 镜像 `androidboot.*`）：

| 项 | 裁剪方向 |
|---|---|
| verified boot / dm-verity | `androidboot.veritymode=disabled` / `androidboot.verifiedbootstate=orange`，或镜像裁剪 |
| SELinux enforcing | `androidboot.selinux=permissive`（X-Kernel kselinux 当前 permissive） |
| userdata encryption (fscrypt) | 关闭 FBE / 用未加密 userdata |
| dynamic partitions | 用 raw ext4/erofs 镜像（X-Kernel kerofs + extent-loop 适配器已就绪） |

把这些作为 `-- <extra launch_cvd args>` 或镜像 cmdline 传入，例如：
```bash
scripts/android/swap-xkernel.sh --cvd-dir ~/cuttlefish -- --androidboot.selinux=permissive
```
（实际 flag 名以目标版本 `launch_cvd` 为准。）

## 8. Triage 流程

按 `init → servicemanager → zygote → system_server → SurfaceFlinger` 顺序推进。
gap-report 的失败标记映射到 provider：

| 标记 | 可能缺口 |
|---|---|
| `Kernel panic` / `Unable to handle` / `Oops` | boot 协议 / 早期 MM / 异常向量 |
| `Unknown syscall` / `ENOSYS` / `Unsupported` | core/ksyscall dispatch 缺 syscall（rseq/membarrier/uffd 等） |
| `Failed to mount` / `mount.*failed` | dm-verity/fscrypt/erofs/loop 适配器、fstab |
| `No such device` + binder | `/dev/binder` 节点 / arena mmap / kfd 跨进程 |
| `binder.*fail` | kbinder 状态机 / TYPE_FD / death notification（见 uapps/binder-raw-test BUGS.md） |
| `selinux.*fail` | kselinux hooks / selinuxfs / load_policy |
| `init: .*failed` | property service / late_init / 缺设备节点 |

在 X-Kernel 开启未知 syscall/ioctl 日志（`core/ksyscall` 的 `ENOSYS`/`Unsupported` 路径）复跑，
逐条形成 gap ticket。Binder 裸协议回归用 `uapps/binder-raw-test`（4 suite）在 guest 验证。

## 9. 已知限制

- CI 通常无嵌套虚拟化，Cuttlefish 实跑需本地/专用 Linux host。
- macOS plain QEMU 上 Cuttlefish hang（缺 host daemons）。
- `guest_swiftshader` 软件渲染性能有限，但足以验证 ABI；gfxstream/host-visible blob 未支持。
- Cuttlefish 镜像可能是 EROFS（Android 16）或 ext4；X-Kernel kerofs 只读 + extent-loop 已接，
  但 super/APEX 经 VFS 挂载的 guest 验证待实跑。
- X-Kernel raw `kernel.bin` 与 Cuttlefish `boot.img`/`vmlinuz` 期望可能不同；
  必要时用 `mkbootimg` 打包或适配 `--kernel_path`。
- 本波**未实跑**（无镜像/网络/KVM 限制）；脚本经 `bash -n` 语法校验，运行时行为待 host 验证。

## 10. 验收清单

- [ ] 官方 Linux kernel + Cuttlefish 到 `adb shell`（基线）
- [ ] X-Kernel 替换后 kernel 启动，console 有 log
- [ ] first-stage init 开始执行
- [ ] 记录第一个失败 syscall/ioctl/mount，形成 gap ticket
- [ ] Binder 裸协议 4 suite 在 guest 全过
- [ ] 图形 guest_swiftshader，SurfaceFlinger 能起（M2）

## 11. 参考

- Cuttlefish 官方文档：<https://source.android.com/docs/setup/create/cuttlefish-use>
- google/android-cuttlefish：<https://github.com/google/android-cuttlefish>
- slp/start-avm：<https://github.com/slp/start-avm>
- slp/cvd2img：<https://github.com/slp/cvd2img>
- qemu-android-arm64：<https://github.com/Ccccccccvvm/qemu-android-arm64>
- ci.android.com：<https://ci.android.com>
- 本仓库：`vendor/aosp-rs/CUTTLEFISH-TESTBED.md`、`vendor/aosp-rs/INTEGRATION.md`、
  `uapps/binder-raw-test/`（guest 裸协议测试）、`docs/android/ci.md`（guest 回归 CI / harness 注册）
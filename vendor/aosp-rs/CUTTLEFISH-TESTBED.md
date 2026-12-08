# Cuttlefish-on-QEMU 测试床 — 准备步骤

> 状态：脚本/文档就绪（第四波），实跑待专用 Linux host + 镜像。
> 对应 `GAPS.md` §9 步骤 2、`INTEGRATION.md` §3 步骤 8。
> 目标：先跑通官方 Linux kernel 的 Cuttlefish，再换 X-Kernel，记录第一个失败点。
>
> **可执行脚本与完整操作手册见 `docs/android/testbed.md`**：
> - `scripts/android/fetch-cuttlefish.sh` — 下载/校验/解压镜像 + host 包（支持离线/dry-run）
> - `scripts/android/run-cuttlefish-qemu.sh` — `launch_cvd --vm_manager=qemu_cli` 基线 + `--kernel-path` 换内核
> - `scripts/android/swap-xkernel.sh` — 定位 X-Kernel `kernel.bin` → 换内核 → 捕获 console/dmesg/logcat → gap report
>
> 本文件保留背景/原理；具体命令以 `docs/android/testbed.md` 为准。

## 1. 为什么选 Cuttlefish + QEMU

- Cuttlefish 是 AOSP 官方参考虚拟设备，虚拟 HAL 开源，无真机 GPU/modem 地狱。
- X-Kernel 的验证工作流基于 QEMU；Cuttlefish 支持 `--vm_manager=qemu_cli`，
  与 X-Kernel 的 `make run` 路径对齐。
- 参考工具链：
  - [google/android-cuttlefish](https://github.com/google/android-cuttlefish)（官方 host 支持）
  - [slp/cvd2img](https://github.com/slp/cvd2img)（Cuttlefish 复合镜像 → QEMU disk）
  - [slp/start-avm](https://github.com/slp/start-avm)（QEMU 启动 Cuttlefish）
  - [Ccccccccvvm/qemu-android-arm64](https://github.com/Ccccccccvvm/qemu-android-arm64)
    （ARM64 Android on QEMU/HVF/KVM，记录 `launch_cvd --vm_manager=qemu_cli`、
    `drm_virgl` / `guest_swiftshader` 两条图形路径）

## 2. 宿主机前提

| 项 | 要求 |
|---|---|
| 架构 | Linux ARM64（Ampere/Graviton/RPi5/Apple Silicon Linux VM）或 x86_64 |
| 虚拟化 | `/dev/kvm` 可写；嵌套虚拟化在 CI 通常不可用，需本地/专用 host |
| QEMU | `qemu-system-aarch64` / `qemu-system-x86_64`，virtio-gpu、virtio-net、virtio-blk、vhost-vsock |
| 工具 | `adb`、`socat`、`libarchive-tools`、`cloud-image-utils`、Java（sdkmanager 可选） |
| 用户组 | `kvm`、`cvdnetwork`、`render`（Cuttlefish host 包要求） |

**注意**：Cuttlefish guest 依赖若干 Linux-only host daemons（keymint/gatekeeper
`secure_env`、`config_server`、logcat/tombstone receivers over virtconsole/vsock）。
在 macOS plain QEMU 上会 hang；测试床应使用 Linux host。

## 3. 获取镜像

从 [ci.android.com](https://ci.android.com) 下载：

- ARM64：`aosp_cf_arm64_only_phone-userdebug`（`-img-*.zip` + `cvd-host_package.tar.gz`）
- x86_64：`aosp_cf_x86_64_phone-userdebug`

分支建议：`aosp-android-latest-release`（稳定）或 `aosp-main`（滚动）。
**锁定一个版本**，不要同时追多个。

```bash
mkdir -p ~/cuttlefish && cd ~/cuttlefish
unzip ~/Downloads/aosp_cf_arm64_only_phone-img-*.zip
tar xf ~/Downloads/cvd-host_package.tar.gz
```

## 4. 路径 A：launch_cvd + qemu_cli（推荐）

```bash
# 安装 Cuttlefish host 包（Debian/Ubuntu）
sudo apt install cuttlefish-base cuttlefish-user
# 或从 cvd-host_package.tar.gz 本地安装

HOME=~/cuttlefish launch_cvd \
  --vm_manager=qemu_cli \
  --gpu_mode=guest_swiftshader \
  --daemon

adb devices    # 0.0.0.0:6520
adb shell getprop ro.build.version.sdk
```

图形先 `guest_swiftshader`（软件渲染），不要一上来追 `gfxstream`/`drm_virgl`。
X-Kernel 当前 virtio-gpu 只支持 guest blob、capset 仅 VIRGL/VIRGL2，
`HOST_VISIBLE=0`，gfxstream 路径不现实。

## 5. 路径 B：cvd2img + start-avm（纯 QEMU）

```bash
mkdir -p ~/cuttlefish/qemu && cd ~/cuttlefish/qemu
cvd2img ..
cd ~/start-avm
./start_avm.sh ~/cuttlefish
# 或容器：./run_podman.sh ~/cuttlefish
```

此路径把 Cuttlefish 复合 GPT 转成 QEMU disk，绕过部分 host daemons，
但可能缺少 keymint/gatekeeper 等服务；适合早期 kernel bring-up，
不适合完整 Android 功能验证。

## 6. Kernel swap procedure（X-Kernel 替换）

1. **基线**：先用官方 kernel 跑通到 `adb shell`，记录 console / dmesg / init log。
2. **定位 kernel  artifacts**：Cuttlefish 使用 `vmlinuz` + `initramfs`（或 `boot.img`）。
   在 `~/cuttlefish` 中找到官方 kernel image 和 ramdisk。
3. **构建 X-Kernel**：
   ```bash
   cp platforms/kplat-aarch64/qemu_defconfig .config
   make defconfig
   make build
   ```
   产出 `Image` / `vmlinuz`（按 X-Kernel boot 协议）。
4. **替换**：用 X-Kernel image 替换官方 `vmlinuz`；initramfs 保留 Android 的
   first-stage init。若 X-Kernel boot 协议不同，需适配 `launch_cvd` 的
   `--kernel_path` / `--initramfs_path`（或自定义 boot.img）。
5. **启动**：重新 `launch_cvd`，捕获 serial console。
6. **记录第一个失败点**：
   - kernel panic / hang？
   - init 第一个失败 syscall / ioctl / mount？
   - 缺 `/dev/binder`？缺 selinuxfs？缺 dm-verity？
7. **审计**：在 X-Kernel 中开启未知 syscall/ioctl 日志（`core/ksyscall` dispatch
   的 `ENOSYS`/`Unsupported` 路径），按 `init → servicemanager → zygote →
   system_server → SurfaceFlinger` 顺序推进。

## 7. 裁剪项（开发模式）

Cuttlefish 开发模式通常可关闭：

- verified boot / dm-verity（`androidboot.veritymode=disabled` 或镜像裁剪）
- SELinux enforcing（`androidboot.selinux=permissive`）
- userdata encryption（fscrypt）
- dynamic partitions（用 raw ext4/erofs 镜像）

**具体 flag 按目标 Android 版本确认**。X-Kernel 当前缺 dm-verity/fscrypt/
overlayfs/erofs，裁剪是 M1 的前提；真机完整启动链留到 M3。

## 8. 验收

- [ ] 官方 Linux kernel + Cuttlefish 到 `adb shell`（基线）
- [ ] X-Kernel 替换后 kernel 启动，console 有 log
- [ ] first-stage init 开始执行
- [ ] 记录第一个失败 syscall/ioctl/mount，形成 gap ticket
- [ ] 图形先 guest_swiftshader，SurfaceFlinger 能起（M2）

## 9. 已知限制

- CI 通常无嵌套虚拟化，Cuttlefish 测试需本地/专用 host。
- macOS plain QEMU 上 Cuttlefish 会 hang（缺 host daemons）。
- `guest_swiftshader` 是软件渲染，性能有限，但足以验证 ABI。
- X-Kernel virtio-gpu 不支持 gfxstream/host-visible blob，M2 图形先走 2D/软件。
- Cuttlefish 镜像可能是 EROFS（Android 16）或 ext4；X-Kernel 缺 EROFS，
  需确认目标镜像格式或补 EROFS（见 GAPS.md 工作包）。

## 10. 参考

- Cuttlefish 官方文档：<https://source.android.com/docs/setup/create/cuttlefish-use>
- google/android-cuttlefish：<https://github.com/google/android-cuttlefish>
- slp/start-avm：<https://github.com/slp/start-avm>
- slp/cvd2img：<https://github.com/slp/cvd2img>
- qemu-android-arm64：<https://github.com/Ccccccccvvm/qemu-android-arm64>
- ci.android.com：<https://ci.android.com>
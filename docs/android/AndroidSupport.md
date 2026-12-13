# X-Kernel 上运行 Android 12（aarch64）

状态：**Android 12 在 X-Kernel 上启动到 Launcher3 桌面**（2026-12-12，分支
`debin/android-arm64`，提交 `c7f61b89`）。

本文记录在 aarch64 上把 Cuttlefish Android 12 用户态跑在 X-Kernel 上的全过程：
运行环境、启动链路、修掉的内核语义问题、镜像侧的 bring-up 绕过、诊断手段、
复现步骤和遗留问题。x86_64 方向的早期工作见
[`xkernel-boot-gap.md`](xkernel-boot-gap.md) 和 [`emulator-path.md`](emulator-path.md)。

## 1. 截图

| 开机动画 | 锁屏（Keyguard） | Launcher3 桌面 |
|---|---|---|
| ![boot animation](images/android12-bootanimation.png) | ![lock screen](images/android12-lockscreen.png) | ![launcher desktop](images/android12-launcher-desktop.png) |

| SystemUI 状态栏 + 系统对话框 | Settings 应用（App info 页面） |
|---|---|
| ![systemui](images/android12-systemui-statusbar.png) | ![settings](images/android12-settings-appinfo.png) |

- **开机动画**：SurfaceFlinger + hwcomposer(ranchu, client 模式) + virtio-gpu 扫描输出。
- **锁屏**：SystemUI 渲染的时钟、日期、通知卡片（"Cuttlefish service is running."）、状态栏。
- **桌面**：Launcher3/Quickstep 主屏，Google 搜索栏、Gallery 图标、Dock（电话/短信/应用/相机）、导航栏。
  该次启动**全程 0 个 Java 致命异常**。
- 中间两张是排查过程中的阶段性截图：SystemUI 状态栏 + "Quickstep isn't responding"，
  以及 Settings 应用的 App info 页面（证明普通 app 的完整界面可以渲染）。

## 2. 运行环境

| 项目 | 取值 |
|---|---|
| 主机 | aarch64 Linux，KVM |
| 虚拟机 | QEMU `virt,gic-version=3`，`-cpu host -accel kvm`，4 vCPU，8 GiB |
| 内核 | X-Kernel `kplat-aarch64`（`platforms/kplat-aarch64/qemu_defconfig` + Android 特性） |
| Android 镜像 | Cuttlefish `aosp_cf_arm64_phone-userdebug`，build 17038929（SPM1.220819.019，Android 12） |
| 图形栈 | virtio-gpu（720x1280）+ minigbm gralloc + ranchu hwcomposer（client 模式）+ SwiftShader Vulkan（`vulkan.pastel`）+ ANGLE |
| 输入 | virtio-keyboard、virtio-tablet |
| 截图 | QEMU QMP `screendump` |

内核 `.config` 在 `qemu_defconfig` 基础上打开：

```
KFEAT_AOSP_BINDER=y  KFEAT_AOSP_PROPERTIES=y  KFEAT_AOSP_ASHMEM=y
KFEAT_AOSP_LOGD=y    KFEAT_AOSP_SELINUX=y     KFEAT_FS_EROFS=y
KFEAT_PSI=y          KFEAT_SYMTAB=y
```

构建：`export PATH=$HOME/.cargo/bin:$PATH && make build`，产物
`target/xkmake/kplat-aarch64/release/kernel.bin`。

## 3. 启动链路与里程碑

```
X-Kernel → first-stage init（ramdisk） → switch_root（两次） → dm-linear super
 → apexd（bootstrap / default 两个挂载命名空间） → linkerconfig → vold/installd
 → zygote64 → system_server（~100 个服务） → SurfaceFlinger 合成
 → SystemUI（状态栏/锁屏） → Launcher3 桌面
```

每一段都卡过，按出现顺序的主要里程碑：

1. aarch64 编译通过，initrd 从设备树 `/chosen` 交接，TBI 标签指针支持 → first-stage init 起来。
2. switch_root、super 分区、APEX 激活、linkerconfig → zygote/system_server 启动。
3. DRM/virtio-gpu 修正 → **开机动画正确渲染**。
4. binder fd 泄漏、COW、binder UID、rlimit 继承等修复 → system_server 不再崩溃，`sys.boot_completed=1`。
5. 关闭 RescueParty、禁用跑不起来的服务、POSIX ACL → 系统稳定运行，**SystemUI / 锁屏**出现。
6. 挂载传播（MS_SLAVE）语义修复 → app 能看到自己的数据目录，**Launcher3 桌面**出现。

## 4. 内核修复（按子系统）

这些都是 X-Kernel 与 Linux 语义不一致导致 Android 失败的地方，修复方向均以 Linux
行为为准。

### 4.1 binder（`aosp/kbinder`）

| 问题 | 现象 | 修复 |
|---|---|---|
| `TYPE_FDA` 接收方 fd 在 `BC_FREE_BUFFER` 时没关闭 | hwbinder 传来的 fence fd 泄漏，SurfaceFlinger fd 用尽 → `BitTube: pipe creation failed (Too many open files)` → "Failed to initialize display event receiver"，system_server 崩溃 | 记录 FDA 安装的 fd，释放 buffer 时关闭（Linux `binder_transaction_buffer_release` → `binder_deferred_fd_close`） |
| `sender_euid` 写死为 0 | 所有调用方看起来都是 root，ActivityManager 以 "belongs to another existing app" 杀掉每个 app | `binder_open` 时记录打开者的 euid（Linux `proc->cred`） |

### 4.2 内存管理（`mm/memspace`）

| 问题 | 现象 | 修复 |
|---|---|---|
| 匿名私有映射的 `mprotect(RW)` 直接把已存在的 PTE 改为可写，包括 fork 后 COW 共享的页 | 链接器把数据页设为只读、修改时临时改可写，zygote 与各 app 写进同一物理页，互相破坏 soinfo 链表 → `linker64` 中 `get_primary_namespace` 空指针 | 私有匿名后端 `on_protect` 不授予写权限，由写缺页决定原地升级或复制（与 Linux 一致，文件私有映射本来就这样做） |
| mremap 合并相邻匿名 VMA 时不检查匿名对象，被并入段的页仍映射但不被对象记录 | 上一条修复后，bionic `__cxa_atexit` 数组写缺页返回 `EFAULT` → system_server SIGSEGV | 写缺页遇到"已映射但对象未记录"的页时，复制当前映射的帧并登记进对象（Linux `do_wp_page` 语义） |

### 4.3 进程与调度（`process/*`、`core/ksyscall/src/task/sched.rs`）

| 问题 | 现象 | 修复 |
|---|---|---|
| fork 不继承 rlimit | init 设置的 `nice 40`、`nofile 32768` 等在子进程中全部丢失 | fork 时复制父进程全部 rlimit（Linux `copy_signal`） |
| `setpriority` 只认 `CAP_SYS_NICE` | app 线程调高优先级 `EACCES` → SystemUI 等 `SecurityException: No permission to set the priority` | 按 Linux `can_nice`：`20 - nice <= RLIMIT_NICE` 即允许 |

### 4.4 挂载与 VFS（`fs/kvfs`）

| 问题 | 现象 | 修复 |
|---|---|---|
| 没有共享子树传播；init 的 bootstrap/default 两个命名空间之间，`/data` 等挂载不在对方的注册表中 | `mount none /data/data /data/user/0 bind rec` 等全部 `EINVAL` | mount/bind 时，路径能到达但未登记的挂载被收编进当前命名空间（近似传播，bring-up 级） |
| `MS_SLAVE` 实现为双向传播 | app 命名空间里挂的数据隔离 tmpfs 传回 zygote | slave 挂载只接收、不向外传播 |
| slave 挂载克隆后变成非 slave 的对等挂载 | 同上，后启动的 app（包括 Launcher）继承 tmpfs 空壳，找不到自己的数据目录 | 克隆挂载继承源挂载的 slave 标记（Linux `clone_mnt` 的 `CL_SLAVE`） |
| POSIX ACL 扩展属性一律 `EOPNOTSUPP` | vold `SetDefaultAcl(/data/media/0)` 失败 → 用户存储准备失败 → PackageManager 销毁用户 0 全部 app 数据 | 按 `inode_owner_or_capable` 接受写入；目前**接受但不存储、不执行**（`get` 返回 `ENODATA`），避免写出 Linux 读不了的磁盘格式 |

### 4.5 网络与 seccomp

| 问题 | 现象 | 修复 |
|---|---|---|
| 零个 fd 的 `SCM_RIGHTS` 被原样转发 | 接收方得到空控制消息，libbase `cmsg_len(16) not long enough` abort（ActivityManager procStart） | 发送端丢弃空 `SCM_RIGHTS`（Linux `scm_fp_copy`） |
| 不支持 `AF_KEY` | netd 交换 BPF 表后用 `socket(AF_KEY)` 做 RCU 屏障失败 → system_server 崩溃 | 有 `CAP_NET_ADMIN` 时提供惰性占位 socket（bring-up） |
| `SECCOMP_RET_TRAP` 被当作不支持直接杀线程 | minijail 日志模式下的 media.swcodec 反复被杀 | 跳过该系统调用并投递可捕获的 `SIGSYS`（`si_code = SYS_SECCOMP`） |

### 4.6 图形（`io/drmdevice`、`drivers/devices/virtio`）

| 问题 | 修复 |
|---|---|
| render 节点不能 `CREATE_DUMB/MAP_DUMB` | dumb buffer 允许在 render 节点使用（bring-up） |
| 不支持 RGBA/ABGR 扫描输出 | 新增 `R8G8B8A8_UNORM`、`XBGR/ABGR8888` |
| stride 大于宽度时画面错乱 | 资源按 `pitch / 4` 的宽度创建 |
| PRIME 导入方 mmap 被拒（设备的偏移表只记得第一个导入者的对象） | 按当前文件自己持有的句柄匹配偏移；修复 SurfaceFlinger `Unable to generate SkImage` abort |

### 4.7 aarch64 bring-up 与其他

- 设备树 `/chosen` 中的 `linux,initrd-*` 交接给 initramfs，initramfs 解包遇到 `# BOOTCONFIG` 尾部停止。
- TBI（`TCR_EL1.TBI0`）+ 缺页地址去标签 + `PR_SET/GET_TAGGED_ADDR_CTRL`（bionic 堆指针带 0xb4 标签）。
- procfs 的 `fd`/`exe`/`cwd` 按读者根目录渲染；`render_components` 跨挂载点改为 Linux `prepend_path` 语义。
- sysfs 提供 `dm-N/slaves/` 与 `loopN/loop/backing_file`（apexd 依赖它从 `/proc/mounts` 重建 APEX 数据库，否则 ExtServices 等 APEX 内 app 不被扫描）。
- x86 专用代码（ptrace `GETREGS`、`epoll_wait`/`poll` 等）加架构门控。
- 互斥锁死锁看门狗阈值 20s → 120s（首次开机 I/O 集中在单条 virtio-blk 队列上，20s 等待属于正常的慢）。

## 5. 镜像侧 bring-up 绕过

这些不是内核修复，而是为了先跑到桌面对镜像做的调整（`tools/patch-parts.sh`、`tools/make-initrd.sh`）：

- **仅 64 位**：改写 system/vendor/odm 的 `abilist`，`ro.zygote=zygote64`；`boringssl_self_test32` 替换为 64 位版本。
- **禁用跑不了的服务**：`drmserver`、`mediaserver`（32 位）、`cas@1.2`、`omx@1.0`（32 位），Cuttlefish RIL；`seriallogging` 改写到 `/dev/null`；从 VINTF 移除 `media.omx`/`cas` 声明，避免 HIDL `getService` 永久等待。
- **音频**：HAL 服务是 32 位，改为 passthrough，由 64 位 audioserver 进程内加载；放开 sphal 命名空间对 VNDK 的链接。
- **fstab**：去掉 avb、fileencryption、checkpoint、zram 等。
- **属性**：`persist.zygote.app_data_isolation=false`、`persist.sys.disable_rescue=true`（写入 system `build.prop`，vendor 分区不能设 `persist.*`），`dalvik.vm.dex2oat64.enabled=true`。
- **linkerconfig**：给 ART 命名空间补 `visible = true`。
- **ext4 镜像离线修补**：Android 镜像使用块去重（`shared_blocks`），debugfs `rm` 会释放仍被引用的块，修补时每次 `rm` 后执行 `e2fsck -fy`。
- **内核参数**：`xkernel.noptracestop=1`（崩溃时直接投递致命信号，不等 crash_dump，否则崩溃的守护进程会永久停在 ptrace 停止状态）。

开机后的交互（截图脚本自动完成）：

- 用键盘 Tab + Enter 关掉 "There's an internal problem with your device"（原因见 §7）。
- virtio-tablet 未绑定显示屏（"associated viewport is not active"），无法滑动解锁；由 root 脚本执行
  `cmd lock_settings set-disabled true; wm dismiss-keyguard; input keyevent KEYCODE_HOME`。
- 首次开机时 app 数据目录建得比 Launcher 启动晚，截图使用第二次开机（复用 `/data`）。

## 6. 诊断手段

内核侧（均通过内核命令行开关开启，默认关闭；**合入主线前需清理**）：

| 开关 | 作用 |
|---|---|
| `xkernel.logtap=<V\|D\|I\|W\|E\|F>` | 在 `writev` 中解码 liblog 记录并打到串口，绕开 logd 直接看 logcat |
| `xkernel.pathtrace=<子串>` | 追踪路径含该子串的 `mkdirat/fchmodat/fchownat/unlinkat`；失败时在调用进程自己的根目录、当前目录和凭据下逐级重新解析路径，标出第一个失败的组件（定位挂载命名空间问题的关键工具） |
| `xkernel.vmatrace=<lo>-<hi>` | 追踪与地址区间相交的 `mmap/munmap/mprotect/mremap/madvise` |
| `xkernel.g43fault=1` | 段错误时打印 aarch64 寄存器、指令字节、栈上返回地址所属 VMA |
| （常开）| epoll_ctl 失败、DRM ioctl/mmap 失败、execve 失败、populate 失败时的 VMA 后端类型 |

用户态侧：

- **xkdiag**：注入 vendor 的 root 服务，周期性把 logcat、ps、线程 wchan、fd 统计、挂载视图打到 `/dev/kmsg`；
  在 post-fs-data 阶段做 linkerconfig/属性修补。
- **first-stage 回归测试**（每次开机自动运行）：`cowtest`（fork/mprotect COW，含两次 fork 场景）、
  `vmatest`（VMA 覆盖）、`tlbtest`（跨 CPU COW 可见性、互斥锁）、`nicetest`（rlimit 继承）、
  `pathtest`（O_PATH + `/proc/self/fd`），以及 `nstest`（unshare + MS_SLAVE 挂载不泄漏）。

## 7. 遗留问题与后续

- **VINTF 兼容性警告**：X-Kernel 的 `uname -r` 是 `10.0`，框架兼容矩阵只认 4.19.191+/5.x 的 Android 内核，
  开机后弹出 "There's an internal problem with your device"。正规做法是报一个合规版本号并提供 `/proc/config.gz`。
- **触摸输入**：virtio-tablet 未与显示屏关联，触摸事件被丢弃。
- **数据库**：Phone/联系人等仍偶发打不开数据库（与首次开机 app 数据目录创建时序有关），不影响桌面。
- **首次开机**：app 数据目录建得比 Launcher 启动晚；当前靠第二次开机规避。
- **与 Linux 不一致、暂不影响启动的点**：
  - `/proc/<pid>/cmdline` 不反映 `argv[0]` 改写（`pidof <包名>` 找不到 app）；
  - `stat` 对 `/proc/<pid>` 返回的 uid 不是进程 uid；
  - 同一文件系统的不同 bind 挂载 `st_dev` 不同；
  - 对 `O_PATH` fd 调用 `fchmod` 成功（Linux 返回 `EBADF`）；
  - POSIX ACL 只接受不执行；挂载传播是 bring-up 级近似，不是完整的传播组实现。
- **性能**：一次干净的首次开机到桌面约 15 分钟（dex2oat + SwiftShader 软件渲染 + 单队列块设备）。
- **代码清理**：诊断开关（§6）、看门狗阈值（`task/ktask/src/api.rs`）、DRM render 节点 dumb buffer 放开等 bring-up 改动需要整理或收敛到正式实现。

## 8. 复现步骤

bring-up 工具链目前在仓库外（`/home/ubuntu/Codes/android-arm64/tools/`）：

| 工具 | 用途 |
|---|---|
| `lpx.py` / `bootimg.py` / `make-gpt.py` | 解析 GPT 与 LP super、解包 boot/vendor_boot v4、生成带分区名的稀疏 GPT 磁盘 `out/os.img` |
| `make-initrd.sh` | vendor ramdisk + generic ramdisk + bootconfig 拼成 `out/initrd.img`（`DIAG=tools/first_stage.sh` 时附带 first-stage 脚本和回归测试） |
| `first_stage.sh` | first-stage 阶段预建 `/dev/block/<dev>` 与 `by-name` 链接，并运行回归测试 |
| `patch-parts.sh` | 离线修补 system/vendor/odm 并写回 `os.img` 的 super 区段 |
| `reset-data.sh` | 恢复干净的 `metadata`/`userdata` |
| `run.sh` | 启动 QEMU（`TIMEOUT`、`TAG`、`EXTRA`、`SHOTS`、`SMP`、`MEM`） |
| `qmp-shot.py` | 按时间表截图、点击（`T<秒>:x,y`）、按键（`K<秒>:qcode`） |
| `inject/xkdiag.{rc,sh}` | 设备内诊断服务 |
| `src/*.c` | 回归测试程序（静态链接） |

典型流程：

```bash
# 1. 构建内核
cd x-kernel-android && export PATH=$HOME/.cargo/bin:$PATH && make build

# 2. 准备镜像（一次性）
cd android-arm64
DIAG=$PWD/tools/first_stage.sh tools/make-initrd.sh
cd out && ../tools/patch-parts.sh

# 3. 首次开机（干净 /data），生成 app 数据目录
../tools/reset-data.sh
EXTRA="xkernel.logtap=E xkernel.noptracestop=1" TIMEOUT=1100 TAG=first ../tools/run.sh

# 4. 第二次开机：关弹框、截桌面
SHOTS="500 600 K610:tab K618:ret 640 K650:esc 680 760" \
EXTRA="xkernel.logtap=E xkernel.noptracestop=1" TIMEOUT=800 TAG=desk ../tools/run.sh
# 截图：out/shot-desk-600s.png 等；串口日志：out/serial-desk.log
```

QEMU 命令行（`run.sh`）：

```bash
qemu-system-aarch64 -machine virt,gic-version=3 -cpu host -accel kvm -smp 4 -m 8G \
  -kernel kernel.bin -initrd initrd.img -append "$CMDLINE" \
  -drive file=os.img,if=none,id=d0,format=raw,cache=unsafe -device virtio-blk-pci,drive=d0 \
  -device virtio-gpu-pci,xres=720,yres=1280 -device virtio-rng-pci \
  -device virtio-keyboard-pci -device virtio-tablet-pci \
  -display none -serial file:serial.log -monitor none \
  -qmp unix:qmp.sock,server,nowait -no-reboot
```

内核命令行（`CMDLINE`）：

```
printk.devkmsg=on init=/init rdinit=/init loop.max_part=7 bootconfig buildvariant=userdebug
androidboot.hardware=cutf_cvm androidboot.force_normal_boot=1 androidboot.slot_suffix=_a
androidboot.fstab_suffix=ext4 androidboot.verifiedbootstate=orange androidboot.veritymode=disabled
androidboot.vbmeta.device_state=unlocked androidboot.selinux=permissive
androidboot.boot_devices=vda,vdb,vdc,vdd,pci0000:00/0000:00:03.0,pci0000:00/0000:00:04.0
androidboot.first_stage_console=1 androidboot.hardware.gralloc=minigbm
androidboot.hardware.hwcomposer=ranchu androidboot.hardware.hwcomposer.mode=client
androidboot.hardware.egl=angle androidboot.hardware.vulkan=pastel androidboot.lcd_density=320
androidboot.serialno=XKERNEL0001
```

## 9. 排查经验

- **先找第一个失败点，再看连锁反应**：大部分崩溃（`DeadSystemException`、各种 ANR）都是 system_server 先死的连带结果。
- **怀疑内核时写最小复现**：COW、挂载传播、rlimit 继承等 bug 都是先在 first-stage 或 xkdiag 中用几十行 C 程序复现，再改内核，并保留为回归测试。
- **离线看镜像要小心**：QEMU 以 `cache=unsafe` 挂盘且被强杀，客户机的页缓存未回写，离线 debugfs 看到的 `/data` 不可靠，应在运行时检查。
- **`/proc/<pid>/root` 不一定代表目标进程的视图**：判断某进程能否访问某路径，用 `xkernel.pathtrace` 在该进程自身上下文中逐级解析。
- **区分 bring-up 绕过和真正修复**：绕过写在镜像脚本或诊断服务里，内核修复以 Linux 语义为准并附上原因注释。

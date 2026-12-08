# kselinux — WIRING（LSM hook 接入面与集成步骤）

本文件定义 `kselinux` 与宿主 crate 之间的 **trait/接口需求**和调用点。
按任务约束，本 crate **不编辑** `kvfs`/`kprocess`/`knet`/`kbinder`/root
`Cargo.toml`/`Kconfig`/`api/kfeat`/`aosp/Kconfig`；以下接线由**集成阶段**统一完成。

`kselinux` 已就绪的公共 API（`src/lib.rs`）：

```text
sid / context / context_bytes / canonical / compute_create / file_context
load_policy / clear_policy / set_enforcing / is_enforcing / policy_snapshot
init_process / process_current / process_prev / set_process_current
fork_process / exit_process / init_thread / fork_thread / exit_thread
thread_attr / set_thread_attr / socket_sid / exec_transition
attr_read / attr_write
selinuxfs_read / selinuxfs_write / selinuxfs_transact
selinuxfs_children / selinuxfs_mode / selinuxfs_parent / selinuxfs_lookup
selinuxfs_status_page
audit_access / access_audit_count / access_denied_count / avc_stats / avc_entries
```

## 1. 集成前置：workspace / Kconfig / kfeat

1. root `Cargo.toml`：
   - `[workspace] members` 加 `"aosp/kselinux"`。
   - `[workspace.dependencies]` 加 `kselinux = { path = "aosp/kselinux" }`。
2. `aosp/Kconfig`：`source "aosp/kselinux/Kconfig"`（符号 `KFEAT_AOSP_SELINUX`，
   depends on `KFEAT_FS`，default n）。
3. `api/kfeat/Cargo.toml`：
   - feature `aosp_selinux = ["dep:kselinux", "kprocess/aosp-selinux",
     "procfs/aosp-selinux", "kbinder/aosp-selinux", "knet/aosp-selinux",
     "kproperties/aosp-selinux"]`。
   - optional dep `kselinux = { workspace = true, optional = true }`。
   - `[package.metadata.cargo-shear] ignored` 加 `"kselinux"`。
   - `kvfs` 无需 feature/dep：访问 hook 用 sink 反转（`kvfs::security::register_access_sink`），
     由 `kselinux` init 注册，避免 kvfs↔kselinux 依赖环。
4. xconfig 自动把 `KFEAT_AOSP_SELINUX` 映射为 cargo feature `aosp_selinux`。

## 1b. 第三波已落地的接线（parent 只需接 kfeat 边）

以下 crate 已加 `aosp-selinux = ["dep:kselinux"]` feature 与 optional dep，
并在生命周期/数据面调用 `kselinux`：

- `kprocess`：`selinux_hooks`（init/fork/exit/thread/exec_transition helper）。
  调用点：`new_init_with_task_number`、`fork_with_task_number`、
  `finish_thread_exit`、`finalize_process_exit_with_publication`。
- `procfs`：`task_nodes/attr.rs`，`/proc/<pid>/attr/{current,prev,exec,fscreate,
  keycreate,sockcreate}` 转发 `attr_read`/`attr_write`；ThreadDir 增 "attr"。
- `kbinder`：`core.rs` `sender_secctx(pid)`，BR_TRANSACTION_SEC_CTX 用发送方
  当前上下文（feature off 时仍为 SECCTX_UNLABELED）。
- `knet`：`socket/general.rs` 创建时记 `sec_sid = socket_sid(tid,pid)`，
  `security_sid()` accessor（SO_PEERSEC 投递后续）。
- `kselinux`：`vfs.rs` selinuxfs SimpleFs 适配器 + `FileSystemType::nodev`
  注册（init 自行挂载 `/sys/fs/selinux`）。
- `kproperties`：`selinux_boot.rs` late-init 读镜像 CIL 调 `load_policy`
  （`cfg(all(feature, not(unittest)))`）。

**第四波已落地**：
- `kexec`/`ksyscall` execve：`exec_request` 在取得 `exe_file` 后读
  `kvfs::security_selinux_xattr(exe_file.path())`，调
  `kprocess::selinux_hooks::exec_transition_from_xattr(pid, tid, bytes)`
  （内部 `kselinux::file_context` + `exec_transition`）。feature off 时 hook 为
  no-op，仅多一次 unchecked xattr 读。
- `kvfs`：新增 `security.rs` permissive 访问审计 hook（sink 反转，无 kselinux dep）：
  `inode_access` 于 `VfsInode::permission`，`xattr_access` 于
  `check_xattr_permission`；`kselinux` init 注册 sink 调 `audit_access`
  （仅计数/允许，不拒绝）。`xattr.rs` 导出 `SECURITY_SELINUX_XATTR` /
  `security_selinux_xattr(path)`。
- `knet`：`GetSocketOption::PeerSecurity(Vec<u8>)` + `GeneralOptions::security_label`
  （`context_bytes(sec_sid)`）；`posix/net` `SO_PEERSEC` getsockopt 投递该标签
  （truncating copy）。Unix stream/dgram/seqpacket 经 general 委托自动获得。

**第六波已落地（enforcing AVC）**：
- `kselinux`：CIL `allow` 规则解析（`policy::AllowRule` / `Policy::allowed_mask` /
  `mask_for` / `allows`）；AVC（`(ssid,tsid,class)->granted mask`，512 条阈值批发
  reclaim，policy load 清空）；`audit_access` 改为按 policy 求值：无 policy/未知
  class 允许，granted 允许，denied 时 enforcing 拒绝、permissive 记录但允许；
  `access_denied_count` / `avc_stats` / `avc_entries`。默认仍 permissive。
- `selinuxfs`：`access` 事务返回真实 allowed/decided/auditdeny 掩码；`enforce`
  写 0/1 切换并同步 status page（已有）。
- `kvfs/security.rs`：`AccessSink` 签名扩为
  `fn(class, perms, subject_pid, subject_tid, object_label: Option<&str>) -> bool`；
  hook 从当前任务取 subject root nr（bring-up pid==tid），从 inode-label 缓存取
  object label；新增 `pub fn set_inode_label(ino, label)` 供集成在 inode/data 锁
  外发布标签。锁序：inode/data -> label 缓存 -> personality。hook 返回决策，
  调用点目前忽略返回值（拒绝接入见下）。

**第七波已落地（enforcing 拒绝真接入 + inode label 发布）**：
- `kvfs/node/inode.rs`：`VfsInode::permission` 在 `inode_access` 返回 `false` 时
  返回 `VfsError::PermissionDenied`（EACCES）；`VfsInode::drop` 调
  `note_selinux_label(ino, None)` 清缓存。
- `kvfs/xattr.rs`：`check_xattr_permission` 在 `xattr_access` 返回 `false` 时拒绝；
  `set_xattr`/`get_xattr`/`get_xattr_unchecked` 成功读写 `security.selinux` 时
  `note_selinux_label(ino, Some(value))` 发布标签，`remove_xattr`/
  `remove_xattr_unchecked` 成功移除时清缓存。
- `kvfs/security.rs`：新增 `is_active()` / `note_selinux_label(ino, Option<&[u8]>)`
  （UTF-8 校验 + 去 NUL，sink 未装时 no-op）；`xattr_access` 改为接收 inode，按
  node_type 取 class、按缓存取 object label，传 `MAY_READ`/`MAY_WRITE` 位。
  **permission-mask 契约**：hook 传 Linux `MAY_*`（EXEC=1/WRITE=2/READ=4），
  personality 侧翻译成 policy class 位。
- `kselinux/policy.rs`：新增 `Policy::perm_mask(class_ix, names)`（名字在 class
  perm 列表的位置即位号）。
- `kselinux/lib.rs`：`kvfs_access_sink` 先经 `may_to_policy_perms` 把 `MAY_*` 翻译
  成 policy class 位（read/write 同名，MAY_EXEC→file `execute`/dir `search`），
  再调 `audit_access`。未知 class/未声明 perm 贡献 0 位（deny_unknown=0 允许）。
- 默认仍 permissive：拒绝仅在 enforcing + 已加载 policy 时发生，boot/单测/guest 不变。
- 测试：`kvfs/ut-tests/security.rs`（label 缓存 set/get/clear、note 发布/非法 UTF-8、
  deny 接入 permission/xattr，自适应 sink）；`kselinux/ut-tests/audit.rs`
  （`perm_mask` 位序、`kvfs_access_sink` MAY 翻译 + enforcing 拒绝）。

**仍待后续**：
- subject 真实 process pid（当前用 task root nr，leader tid==pid 可匹配；非 leader
  线程按 unlabeled）；生产宜把 ProcSec/ThreadSec 嵌入 cred/task 并传真实 tgid。
- inode-label 缓存按裸 ino 键控，跨 superblock 同号 inode 会别名（bring-up 限制，
  permissive 无影响）；生产宜按 (superblock, ino) 键控。
- 新建 inode 标签（`selinux_inode_init_security` / compute_create 写回 xattr）。
- `dontaudit`/`auditallow`/`neverallow`、MLS constraints、per-cgroup、selinuxfs
  transaction 每 open reply、SO_PEERSEC connected Unix 返回 peer 标签。

## 2. kvfs hook（xattr / namei / inode / selinuxfs / procfs attr）

### 2.1 文件标签来源（xattr provider）

`kselinux::file_context(xattr: Option<&[u8]>) -> String` 已实现纯标签规则。
kvfs 在 inode 初始化/读取标签时提供 `security.selinux` xattr 字节：

```rust
/// kvfs 侧建议 trait：向 personality 提供 inode 的 security.selinux 值。
pub trait SecurityXattrSource {
    /// 读取 inode 的 security.selinux xattr；无则 None。
    fn security_selinux_xattr(&self, inode: &VfsInode) -> Option<Vec<u8>>;
}
// 调用：let label = kselinux::file_context(src.security_selinux_xattr(inode).as_deref());
```

- 新建 inode 标签（`selinux_inode_init_security`）：集成用
  `kselinux::compute_create(parent_label, dir_label, class, name)` 或
  `thread_attr(tid, FSCREATE)` 决定，再写回 xattr。permissive 阶段可先只读不写。
- namei/inode 访问 hook：permissive **不拒绝**，仅（可选）记录。enforcing 阶段
  再在此调用 AVC。

### 2.2 selinuxfs 挂载投影

`kselinux` 提供数据面（inode/mode/children/read/write/transact）。kvfs/devfs 侧
实现一个 `FileSystem`/`DeviceFileOps` 适配器，把下列调用转发：

```rust
// 建议适配器调用映射：
lookup(dir, name)      -> kselinux::selinuxfs_lookup(dir, name)
readdir(dir)           -> kselinux::selinuxfs_children(dir)
stat(ino).mode         -> kselinux::selinuxfs_mode(ino)
read(ino)              -> kselinux::selinuxfs_read(ino)
write(ino, data)       -> kselinux::selinuxfs_write(ino, data)
// write-then-read 事务文件（context/access/create/member/relabel/user）：
//   每 open 保存 reply；write 时 reply = kselinux::selinuxfs_transact(name, data)；
//   read 时返回 reply。
// status 节点：mmap 共享页，内容 = kselinux::selinuxfs_status_page()（20 字节）。
```

挂载点 `/sys/fs/selinux`，fs_type `"selinuxfs"`。`is_transaction(name)` 与
`fixed_name(ino)` 已由 `kselinux::selinuxfs` 导出供适配器判断。

### 2.3 /proc/<pid>/attr 节点

procfs 侧为每个进程暴露 `attr/{current,prev,exec,fscreate,keycreate,sockcreate}`：

```rust
read  -> kselinux::attr_read(pid, tid, which)
write -> kselinux::attr_write(pid, tid, which, data, caller_tid)
```

`which` 用 `kselinux::context::{CURRENT,PREV,EXEC,FSCREATE,KEYCREATE,SOCKCREATE}`。
`caller_tid` 由 procfs 从当前线程取，用于本线程写校验。

## 3. kprocess hook（exec / cred / fork / exit / identity）

```rust
/// 建议 kprocess 在生命周期点调用：
/// 进程创建（init/first-stage）：
kselinux::init_process(pid, current_ctx, prev_ctx);
kselinux::init_thread(tid);
/// fork/clone：
kselinux::fork_process(parent_pid, child_pid);
kselinux::fork_thread(parent_tid, child_tid);
/// execve（在 cred 转换处，file_ctx 为可执行文件的 security.selinux 标签）：
let new_sid = kselinux::exec_transition(pid, tid, &file_ctx);
/// 进程/线程退出：
kselinux::exit_process(pid);
kselinux::exit_thread(tid);
/// setcon（dyntransition）：
kselinux::set_process_current(pid, kselinux::sid(canonical_ctx));
```

**生产存储迁移（建议）**：当前 `ProcSec`/`ThreadSec` 存于 crate 侧表（按 PID/TID）。
集成宜把这两个类型嵌入 `kcred::Cred` / `ktask::Task`，使生命周期随 task，避免 PID
复用别名。迁移后 `kselinux` 侧表可退役，API 改为接受 `&ProcSec`/`&ThreadSec`。
本 crate 已把 `ProcSec`/`ThreadSec` 设计为可嵌入（`Clone`/`Default`/原子字段）。

## 4. knet hook（socket）

```rust
/// socket 创建时取标签：
let sid = kselinux::socket_sid(tid, pid);
let label = kselinux::context_bytes(sid); // SO_PEERSEC /  socket 安全上下文
```

`sockcreate` 线程属性优先，否则进程 current。permissive 不拒绝 socket 访问。

## 5. kbinder hook（事务安全上下文）

```rust
/// BR_TRANSACTION_SEC_CTX：发送方当前上下文（NUL 结尾）。
let secctx = kselinux::context_bytes(kselinux::process_current(sender_pid))
    .unwrap_or_else(|| kselinux::SECCTX_UNLABELED.to_vec());
```

servicemanager 的 access 检查在 permissive 阶段恒允许；enforcing 阶段接 AVC。

## 6. 策略加载（init 第一阶段）

集成从镜像读取 CIL 文件（secilc 顺序），调用 `kselinux::load_policy(&texts)`：

```text
/system/etc/selinux/plat_sepolicy.cil
/system/etc/selinux/mapping/{ver}.cil
/system/etc/selinux/mapping/{ver}.compat.cil
/system_ext/etc/selinux/system_ext_sepolicy.cil
/system_ext/etc/selinux/mapping/{ver}.cil
/system_ext/etc/selinux/mapping/{ver}.compat.cil
/product/etc/selinux/product_sepolicy.cil
/product/etc/selinux/mapping/{ver}.cil
/vendor/etc/selinux/plat_pub_versioned.cil
/vendor/etc/selinux/vendor_sepolicy.cil
/odm/etc/selinux/odm_sepolicy.cil
```

`{ver}` 来自 `/vendor/etc/selinux/plat_sepolicy_vers.txt`。selinuxfs `load` 写
（binary policy）当前丢弃缓存并 bump policyload；集成可在此重读 CIL 再
`load_policy`。`set_enforcing` 由 `enforce` 写驱动（permissive 仅上报）。

## 7. 验收（集成阶段）

- [ ] `KFEAT_AOSP_SELINUX=y` 时 crate 链入内核，`make build/clippy` 通过。
- [ ] `make unittest UNITTEST_CRATE=kselinux` 全绿。
- [ ] `/sys/fs/selinux/enforce` 读 "0"；`policyvers` 读 "33"。
- [ ] `load_policy` 后 `class/process/index` 读正确；`create` 事务返回 transition。
- [ ] `/proc/<pid>/attr/current` 读写正确；exec 后 prev/current 更新。
- [ ] fork/exit 后侧表无泄漏（或已迁移到 cred/task）。
- [ ] dylint（pinned 版本）通过。
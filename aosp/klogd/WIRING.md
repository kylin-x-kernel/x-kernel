# klogd — WIRING (for the parent / integrator)

This crate is **not** yet a workspace member. The following edits are outside
this subagent's allowed paths (root `Cargo.toml`/`Kconfig`, `api/kfeat`,
`aosp/Kconfig`) and must be applied by the integrator.

## 1. root `Cargo.toml`

- `[workspace] members`: add `"aosp/klogd"`.
- `[workspace.dependencies]`: add `klogd = { path = "aosp/klogd" }`.

## 2. root `Kconfig` / `aosp/Kconfig`

- Add `source "aosp/klogd/Kconfig"` under the Android menu.

## 3. `api/kfeat/Cargo.toml`

- Feature: `aosp_logd = ["dep:klogd"]`
  (Kconfig `KFEAT_AOSP_LOGD` maps to cargo feature `aosp_logd`).
- Dependency: `klogd = { workspace = true, optional = true }`.
- `[package.metadata.cargo-shear] ignored`: add `"klogd"`.

## 4. Boot integration (call site)

`klogd::service::start()` must be called once during boot, after the filesystem
and network stacks are up and a filesystem context exists (it creates
`/dev/socket` and binds pathname sockets). A natural place is a late init stage
in `core/kruntime` or the entry boot sequence, gated on `KFEAT_AOSP_LOGD`. This
call site is outside this subagent's edit scope.

```rust
#[cfg(feature = "aosp_logd")]
klogd::service::start()?;
```

## 5. Enable for a build

```
KFEAT_AOSP_LOGD=y
```

## Outstanding integration needs

- ~~**Per-sender identity**~~ ✅ RESOLVED（第五波）：logdw 启用
  `SO_PASSCRED`（`SetSocketOption::PassCredentials(&true)`），recv 带
  `RecvOptions.ancillary`，`sender_from_ancillary` 解析
  `KernelAncillaryData::Credentials(SenderCredentials)` 填 pid/uid/gid。
  `Entry` 新增 `gid` 字段（v4 reader packet 仍只携带 uid，同 Linux）。
- ~~**Coexistence with real logd**~~ ✅ RESOLVED（第五波）：knet 新增
  `unix::register_path_takeover(path, hook)`；`lookup_or_create_bind_entry`
  在路径 bind 成功后触发一次性 hook。klogd start 为三个端点注册 `stop`；
  userspace logd 绑定同路径时 `stop()` 置 STOP 并 shutdown 内核 socket，
  阻塞的 recv/accept 循环醒来退出，端点让给 userspace。

## 第五波状态（SO_PASSCRED + 共存）

- `service.rs`：logdw `SO_PASSCRED` + ancillary 解析；`stop()`/`is_stopped()`；
  全局 `SOCKETS`（static_lock）+ `STOP`；accept/serve 循环检查 STOP。
- `entry.rs`：`gid` 字段 + `parse_with_cred`；`buffer.rs` ingest 带 gid。
- `net/knet/src/unix.rs`：`register_path_takeover` / `notify_path_takeover`
  （PATH_TAKEOVER lazy_static），路径 bind 成功后通知。
- 测试：`ut-tests/service.rs`（ancillary 解析 4 个）；entry/buffer 测试更新 gid。
- 仍待后续：SO_PEERSEC/SELinux 标签投递、per-buffer prune list、真实 logd
  共存的实际 guest 验证（需 rootfs/Cuttlefish）。

## 第二波接线状态（已完成）

- **Boot 调用点已接**：`service.rs` 末尾新增 `#[macros::register_init]
  register_logd_service`，把 `start_late`（包装 `start()`，失败仅 warn）注册到
  `kruntime::register_late_init`。kruntime 在 `late_init_main` 末尾（fs/net 就绪
  后、spawn PID 1 前）统一 drain 这些 late 回调（`#[cfg(not(unittest))]`，单测
  boot 不受影响）。因此**无需**改 root Cargo.toml/Kconfig/api/kfeat/entry：crate
  经 `kfeat/aosp_logd` 链接后，其 initcall 自动注册。
- 新增 crate 依赖：`kruntime`、`macros`（仅用于 late-init 注册）。
- workspace member/dep、Kconfig source、kfeat feature 已由第一波接好。
- 仍待后续：SO_PASSCRED 每发送者身份；与真实 logd 共存的生命周期钩子。
- 编译验证：子 agent 不跑 make build/clippy；已对自有文件 rustfmt，并用
  `cargo check -p entry --features <配置集>` 做类型检查（见 parent 集成日志）。
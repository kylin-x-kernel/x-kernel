# Android guest 回归 CI

> 状态：第七波。guest binder 裸协议 4 suite 已 **65/65 全过**（K1/K2 修复后）。
> 本文档定义如何把该回归持久化到 CI / Starry Test Harness。

## 1. 两条回归路径

| 路径 | 入口 | 适用 |
|---|---|---|
| 本仓库 QEMU guest | `scripts/android/ci-guest-binder-regression.sh` | 每次内核改动后快速回归 Binder ABI（TCG/KVM） |
| Starry Test Harness | `uapps/binder-raw-test/harness/`（case.toml + README） | 跨仓库 daily/longevity 矩阵 |

两者跑同一组 guest 二进制（`uapps/binder-raw-test/out/`），断言一致。

## 2. 本仓库 CI 脚本

```sh
# 完整：构建 + rootfs + 注入 + guest 跑
scripts/android/ci-guest-binder-regression.sh --timeout 600

# 已有 rootfs / bundle（增量）
scripts/android/ci-guest-binder-regression.sh --skip-build --skip-rootfs --disk-img disk.img
```

行为：
- `make defconfig && make build`（**普通 bundle**，非 unittest）。
- `make rootfs` + `make uapps UAPPS=binder-raw-test` + `debugfs rm /usr/sbin/init`
  （让 init.sh 落到 login shell → profile.d autostart → 跑 suite → exit → 关机）。
- 调 `run-guest-binder-tests.sh`，serial + summary 始终保留在 `--log-dir`。
- 失败打印 serial 路径并 exit 1；成功 exit 0。

**并发约束**：脚本跑 `make build` 会覆盖共享 `kernel.bin` bundle。不要与
`make unittest` 或另一个 guest run 并发。CI 里串行调度该 stage。

### Jenkins stage 示例

```groovy
stage('Android guest binder regression') {
    // 需专用 host：aarch64 + KVM，或 x86_64 + TCG（慢）。CI 通常无嵌套虚拟化，
    // Cuttlefish 实跑不在此 stage（见 testbed.md）。
    sh 'scripts/android/ci-guest-binder-regression.sh --timeout 900 --log-dir target/android-logs'
    archiveArtifacts artifacts: 'target/android-logs/**', allowEmptyArchive: true
}
```

失败时 `target/android-logs/serial-*.log` + `summary-*.txt` 被归档供 triage。

## 3. Starry Test Harness 注册

见 `uapps/binder-raw-test/harness/README.md`：
1. `make uapps UAPPS=binder-raw-test` 产出 4 个静态 aarch64 suite + runner。
2. 拷贝到 harness `tests/cases/binder-raw-test/aarch64/bin/`。
3. 把 `harness/case.toml` 的 `[[cases]]` + `[[cases.inject]]` 加进 suite.toml。
4. `XKERNEL_REMOTE=... ARCH=aarch64 CASES=binder-raw-test make ci-test run`。

仅 aarch64（suite 用 arm64 `svc #0`）；其它 arch 需先移植 `binder_raw.h`。

## 4. 定期回归建议

- **每次 PR**：本仓库 QEMU guest stage（TCG 也可，~分钟级）。
- **daily**：Starry harness `CASES=binder-raw-test`（aarch64 KVM host）。
- **longevity**：harness longevity 矩阵重复跑 refs/unwind，捕获偶发 hang/PI 回归。
- 失败保留 serial；按 `uapps/binder-raw-test/BUGS.md` 的断言→provider 映射 triage。

## 5. 已知限制

- x86_64 host 无 arm64 KVM → TCG，慢但功能正确；Cuttlefish 实跑需 aarch64 KVM host。
- guest rootfs 用 debian-openrc（有 profile.d）；autostart 依赖 `rm /usr/sbin/init`。
- flaky parallel 单测 `exited_task_last_external_owner_can_release_under_irq_guard`
  已改 `#[def_test(serial)]`（第七波），组合跑不再偶发 NULL-deref。

## 6. 参考

- `docs/android/testbed.md`（Cuttlefish 测试床）
- `uapps/binder-raw-test/{WIRING.md,BUGS.md,harness/}`
- `docs/ai/skills/test-harness/references/starry-test-harness.md`
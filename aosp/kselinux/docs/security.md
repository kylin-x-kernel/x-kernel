# kselinux — 安全与可靠性分析

## 信任模型

```text
AOSP 用户态（init/libselinux/app） ── 不可信 ──▶ selinuxfs 写 / attr 写 / CIL 文本
宿主 hook（kvfs/kprocess/knet/kbinder） ── 已验证边界 ──▶ kselinux 公共 API
```

- selinuxfs 请求、`/proc/<pid>/attr` 写入、CIL 策略文本均为**不可信/部分可信**输入，
  在边界校验。
- 宿主 hook 提供的 PID/TID、xattr 字节视为已过宿主各自边界校验；本 crate 不重复
  做用户内存 I/O。
- permissive 里程碑**不做授权决策**：`access` 恒允许，`enforce` 仅上报。本 crate
  当前不是安全 enforcement 点。

## 外部边界 / 攻击面

| 输入 | 来源 | 处理 |
|---|---|---|
| selinuxfs 事务请求（access/create/context/…） | 用户态 write | `transact` 校验上下文/class，malformed → EINVAL |
| `/proc/<pid>/attr` 写 | 用户态 write | 仅本线程可写；canonical 校验；空值清除 |
| CIL 策略文本 | 系统镜像（部分可信） | `cil.rs` 容错解析，跳过 malformed，不 panic |
| `security.selinux` xattr 值 | kvfs hook | 取首个 NUL 前；空/缺失 → unlabeled |
| enforce/load/bool 写 | 用户态（root） | `int_arg` 解析；当前不据此拒绝访问 |

不直接与用户内存指针、MMIO/PIO、DMA 缓冲交互；用户内存 I/O 由宿主 hook 完成。

## unsafe 代码清单

全局状态用 `ksync::Mutex` + `klazy::Lazy`（其内部 unsafe 由那些 crate 承担并审计）。
`Arc<Policy>` 快照共享只读策略。本 crate 的 `unsafe` 仅在 `vfs.rs` 的 status page：

- `status_page_ensure`：`write_bytes` 清零刚分配、独占持有的基页；
  `copy_nonoverlapping` 以 ≤ STATUS_LEN(20) 字节的 status 种子页。
- `status_page_sync`：`copy_nonoverlapping` 把 status 更新镜像进已分配的页。

安全理由：页由 `alloc_pages(1, PAGE_SIZE_4K)` 分配并经 `STATUS_PAGE` 独占持有、
内核生命周期不释放；kernel VA 在内核直接映射内可写；拷贝长度 ≤ 20 字节，远小于
基页，无越界。用户态只读映射同一物理页（`map_physical_owned`），不能写回。

## 内存安全不变量

- `SidTable`：SID 0 保留为 none；SID = contexts 索引 + 1；`get` 对 0/越界返回 None。
- `Policy`：type id 与 type_names 索引一致；class index = classes 位置 + 1；
  attr_sets 索引与 `Who::Attr` 一致。
- `ContextStore`：侧表条目由 init/fork 建立、exit 清除；原子字段读写用 Relaxed
  （在状态锁内或单线程语义下）。
- status page：seqlock 发布，偶数序列最后写入，保证 mmap 读者看到一致快照；
  真实基页由 `STATUS_PAGE` 单例持有，内核写 kernel VA、用户态只读映射物理页。

## 线程安全

- `Selinux: Sync`（`Mutex<State>` + `AtomicBool`）。全局 `Lazy<Selinux>` 可跨 CPU 共享。
- 所有可变状态在单一 `Mutex<State>` 内；status page 另有 `STATUS_PAGE` 锁，
  锁序 personality → page（见 design.md 并发模型），无反向嵌套。
- `enforcing` 原子读无锁；写时在状态锁内 republish status。
- 纯模块（policy/cil/sid/context）无共享态，天然可重入。
- **不可在 IRQ/softirq 上下文取状态锁**（sleeping mutex）。

## 威胁分析

| 威胁 | 影响 | 缓解 |
|---|---|---|
| malformed CIL 触发 panic | DoS | 容错解析，bounds-checked paren matcher，跳过坏语句 |
| 伪造 attr 写改他进程上下文 | 越权 | `caller_tid == tid` 检查；current 写需非空 canonical |
| PID/TID 复用别名旧标签 | 错误标签 | exit hook 清侧表；生产迁移到 cred/task（已知限制） |
| selinuxfs 请求注入 | 解析错误 | canonical/class 校验，EINVAL 拒绝 |
| status page 撕裂读 | libselinux 误判 | seqlock 偶数序列发布 |
| permissive 被误当 enforcing | 安全错觉 | 文档/`enforce` 上报明确；enforcing 未实现 |

## 故障模式与影响分析（FMEA）

| 故障 | 原因 | 局部影响 | 系统影响 | 严重度 | 处理 |
|---|---|---|---|---|---|
| CIL 解析跳过语句 | malformed/截断 | 策略缺项 | transition 缺失，context 保留 | 中 | 容错跳过，不 panic |
| canonical 失败 | 未知 user/role/type | 返回 EINVAL | 用户态请求失败 | 低 | `?` 传播 |
| 策略未加载 | boot 早期 | 空策略 | 仅形状校验 | 低 | 默认空策略 |
| 侧表条目泄漏 | exit hook 未接 | 内存增长 | 长期运行膨胀 | 中 | 集成接 exit hook |
| 锁内分配失败 | OOM | 操作失败 | 该 syscall 失败 | 中 | KResult 传播 |

## 故障管理

- 错误统一 `KResult`/`KError`，`?` 传播；**无 reachable panic**，无 `todo!`/
  `unimplemented!`。
- CIL 解析 infallible（跳过坏语句）；context 代数返回 `ContextError::Invalid`，
  边界映射为 `KError::InvalidInput`。
- 锁无 poisoning 恢复需求（ksync mutex 语义）；持锁计算前先克隆快照缩短临界区。

## 隐私分析

本 crate 处理安全标签（user:role:type:level）与策略元数据，不读取用户文件内容、
密钥或个人数据。上下文标签本身可能揭示进程角色，属 SELinux 固有语义。

## 已知限制

- **permissive**：从不拒绝访问；`access` 恒允许；不是 enforcement 点。
- **无 AVC / enforcing**：allow/neverallow 未建模；class/perm 覆盖不全。
- **侧表存储**：上下文按 PID/TID 侧表，依赖 exit hook 清理；PID 复用窗口内可能
  别名。生产应嵌入 cred/task。
- **无 binary policydb 加载**：只解析 CIL；`load` 节点丢缓存，由集成重读 CIL。
- **无 MLS 约束 / constraints / default_* 语句**：compute_create 用无 default_* 语义。
- **LSM hook 未接线**：本 crate 只提供 API；kvfs/kprocess/knet/kbinder 调用点由
  集成阶段添加（`WIRING.md`）。
- **selinuxfs VFS 投影未接**：inode/mode/children/read/write 数据面就绪，挂载与
  file ops 由集成提供。

## 审计清单

- [ ] 所有公共 API 在任务上下文调用，IRQ 上下文不取状态锁。
- [ ] CIL 解析对截断/不平衡/非法输入不 panic（有 `#[def_test]` 覆盖）。
- [ ] attr 写仅本线程；current/prev 写语义符合 Linux。
- [ ] SID 0 保留；越界 SID 返回 None。
- [ ] status page seqlock 偶数序列最后发布；真实页 mmap 主路径可用（非 ENODEV）。
- [ ] exit hook 清侧表（集成阶段验证）。
- [ ] status page `unsafe` 仅限已分配独占基页、拷贝 ≤ STATUS_LEN；无 `todo!`/
      `unimplemented!`/reachable panic。
- [ ] permissive 语义明确，不被误读为 enforcing。
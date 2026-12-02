# svn-next 设计方案

| 项目 | 内容 |
| --- | --- |
| 版本 | v0.1（M0 契约先行） |
| 日期 | 2026-11-10 |
| 状态 | 待评审 |
| 工作区 | `svn-next-ai` |

## 1. 目标与范围

参考 SVN 的核心语义，用现代技术栈重新设计实现一个集中式版本控制系统：客户端 Electron，服务端 Rust。不追求 SVN 全量功能，只实现检出、提交等核心闭环，但要求工程上可运维、容量可控。

### 1.1 保留的 SVN 语义

- 单一权威服务端，客户端不保存完整历史。
- 全局单调递增版本号 `rN`，一次提交产生一个版本。
- 路径级权限控制。
- 瘦工作副本：只缓存当前基线内容，历史留在服务端。
- 混合版本工作副本：每个条目自带 `base_rev`。
- 锁机制（`needs-lock` 语义）。
- 删除是可回滚的历史事件，不是数据擦除。

### 1.2 明确不做（Out of scope）

- **不兼容 SVN 网络协议，不提供 `svn dump` 或历史仓库导入能力**（2026-11-10 确认移除）。`import` 从本地目录导入首个 revision 属于内容初始化，不是历史迁移，二者不要混淆。
- 不实现 WebDAV / DeltaV、svndiff、`.svn` 目录格式。
- 不实现 `blame`、`externals`、服务端 hook、完整 property / revprop 体系。
- 不引入 Git 式 DAG、本地全历史、分支合并。
- **不提供分支与标签**：没有 `branch` / `tag` / `ref` 概念，也不采用「用 `/branches`、`/tags` 目录约定模拟分支」的做法。仓库只有一条线性主干，版本定位只用全局 `rN`；`checkout -r <rev>` 是按版本号检出历史快照，不是切换分支。用户自建的普通数据目录（如 `202610`、`202611`）属于业务数据，照常支持。
- 不实现独立的 LFS 服务；大文件用 CAS 分块去重与容量治理解决。
- 不提供按月份分区隔离存储布局（`PARTITIONED`）：全仓库统一共享 CAS，不拆分对象池。

### 1.3 MVP 功能集

| 类别 | 命令 |
| --- | --- |
| 仓库 | `RequestRepo` 申请 / 管理员审批、`ListRepos` / `info`、`import`（本地目录导入首个版本）、owner 自助成员管理与仓库状态 |
| 成员 | owner 增删成员 / 调整角色 / 按用户名搜索；仅成员可检出、提交、清理 |
| 读取 | `checkout`（支持 depth / 稀疏路径）、`log`、`status`、`diff` |
| 写入 | `add`、`delete`、`rename`、`commit`、`update`、`revert` |
| 冲突 | 文本三方合并、冲突元数据、客户端三栏解决 |
| 容量 | 空间面板、释放量预估、用户主动彻底删除、配额预检；admin 配置全局默认与单仓库配额 |
| 用户体系 | LDAP / 本地登录、自助注册、管理员审批、PAT 管理 |

## 2. 总体架构

```
Electron 客户端                          Rust 服务端
┌───────────────────────────┐          ┌───────────────────────────┐
│ Renderer  React + TS      │          │ API / Auth / ACL           │
│ Preload   类型化 IPC       │  gRPC    │ RepoService                │
│ Main      napi-rs addon   │ ◄──────► │ CAS + 元数据 DB             │
│ .vcs/     wc.db+pristine  │ HTTP/2   │ GC / Quota / Retention     │
└───────────────────────────┘   TLS    └───────────────────────────┘
              ▲                                    ▲
              └──────── vcs-core (Rust) ──────────┘
```

**关键决策：所有版本控制逻辑只实现一次，放在 Rust crate `vcs-core` 中。** 服务端直接调用，Electron 主进程经 napi-rs 原生模块调用同一份代码；TypeScript 只负责界面。这样工作副本引擎、增量算法、三方合并不会出现「JS 版与 Rust 版语义不一致」这类最难排查的问题。

Electron 渲染进程不直接发网络请求：所有仓库操作经 `contextBridge` 暴露的类型化 IPC 到主进程，由 Rust core 内的 gRPC 客户端发出。避免浏览器环境无法原生使用 gRPC 的问题，也便于统一 token 与重试。

## 3. 技术选型

| 层 | 选型 | 理由 |
| --- | --- | --- |
| 传输 | tonic gRPC（HTTP/2）+ rustls，双向流式；预留 HTTPS/1.1 + JSON/chunked 兼容通道 | 大对象传输；企业代理/防火墙兜底；传输层与业务逻辑解耦 |
| 服务端 | tokio + tonic + axum（管理/健康）+ sqlx + ldap3 + argon2 + jsonwebtoken + tracing | 异步 IO；内建认证，不依赖外部 IdP |
| 存储（服务端） | **统一的本地共享 CAS**（`SHARED_CAS`）：`repo/objects/`，blake3 + zstd + FastCDC 分块 | 全仓库单一对象池，不分区隔离；不引入 S3 / MinIO 等外部存储；跨版本、跨路径去重，增量只传缺失块 |
| 元数据 | SQLite（单机） | 强事务，唯一写入点；多机方案不在当前范围 |
| 客户端核心 | Rust `vcs-core` + **napi-rs 原生模块**，SQLite 管 `wc.db` | 已确认不采用 sidecar；与服务端同一份语义，离线操作快 |
| 桌面 | Electron + Vite + React + TS，虚拟列表 + Monaco diff | 只做 UI，不碰版本算法 |
| 认证 | 内建 `AuthService`：LDAP（LDAPS / StartTLS）+ 本地账号（自助注册 + 管理员审批）；JWT + PAT，token 存系统钥匙串 | 不依赖外部 IdP；审批与禁用可通过 `token_version` 即时吊销凭证 |

本机检测到 Rust 1.95、Node 22，**未安装 protoc**。M1 生成 gRPC 代码时使用 `protoc-bin-vendored` 提供编译器，避免要求开发者预装 protoc；CI 中同样使用该方式做 proto 语法校验。

## 4. 数据模型

### 4.1 服务端对象模型

- **Blob**：文件内容经 FastCDC 分块、zstd 压缩后，以 blake3 哈希为地址存入 CAS。
- **Tree**：不可变目录快照，`name → { kind, hash, size, props }`，Merkle 结构。每个 revision 的 `root_tree` 是**完整快照**，不是增量 delta 链。
- **Revision**：`{ rev rN, root_tree, parent_rev, author, message, committed_at }`，`revisions` 表是唯一写入点。

读 `path@rev` 即从 `root_tree` 逐级下钻，复杂度 O(目录深度)；`checkout` / `update` 退化为两次 tree 的 diff。「完整快照」这个选择在容量治理上带来一个关键好处：切断旧版本引用后做一次可达性标记，老数据自然成为孤儿，无需重放 delta 链即可裁剪。

磁盘布局（M1 已落地为服务端存储根目录，见 §11.2）：

```
<server-root>/
├── server.db                   # SQLite：repos / revisions / users / quota / audit …
├── server.secret                # JWT HS256 签名密钥，0600，首次启动生成
├── objects/                    # CAS：不可变内容块（全仓库共享一个对象池）
│   ├── ab/12e9c4…              # 前两级哈希做目录分片
│   └── 9f/03c1a7…
└── tmp/                        # 写入暂存区，仅用于原子 rename
```

对象文件首字节是压缩标记（`0` 原样 / `1` zstd 帧），因此「小对象不压缩、大对象压缩」不会引入第二个文件扩展名或额外元数据表。

### 4.1.1 树对象的规范编码

树对象必须**逐字节可复现**：同样的目录内容在任何平台、任何写入顺序下都要产生相同字节，否则 blake3 地址漂移，去重与「同一内容只存一份」的承诺就失效。因此不采用 serde/bincode 之类可能随版本改变布局的格式，而是手写定长小端编码：

```
"VCSTREE1"            8 字节魔数（布局变更必须升版本）
count                 u32 LE
重复 count 次，按 name 的字节序排序：
  kind                u8   （1=file, 2=dir, 3=symlink）
  size                u64 LE
  hash                32 字节
  name_len            u32 LE
  name                UTF-8 字节，禁止包含 '/'、'.'、'..' 或为空
```

排序是编码的一部分而不是调用方的责任——写入顺序不影响地址，这一点由单测 `encoding_is_order_independent` 钉住。解码遇到魔数不符、截断、尾部多余字节一律报 `TreeConflict`，不静默截断。

### 4.2 元数据 schema

见 `schema/server.sql`。核心表：

| 表 | 职责 |
| --- | --- |
| `repos` / `revisions` / `revision_changes` | 版本与变更元数据，**永久保留**；`repos` 另含 owner、状态与核定配额 |
| `repo_creation_requests` | 仓库创建申请与审批记录（未审批不分配 `repo_id`、不创建 CAS 目录） |
| `repo_quota_requests` | 扩容申请与审批记录（固定 +10 GiB，审批时参考数据卷可用空间） |
| `repo_members` | 仓库成员与角色；成员资格是使用仓库的第一道门 |
| `objects` / `trees` | CAS 对象索引、大小、`first_seen_rev`，支撑可达性计算 |
| `purged_paths` | 路径级裁剪标记，GC 可达性遍历时跳过 |
| `gc_jobs` | 异步 GC 任务状态与进度 |
| `quota_usage` | 容量占用缓存（§43 之后按仓库实时计量，这张表已不再写入） |
| `system_settings` | 全局默认配额等服务端级配置（KV，`default_quota_*`） |
| `upload_sessions` | 两阶段提交会话与断点续传 |
| `users` / `registration_requests` / `pat_tokens` | 用户、注册审批、个人访问令牌 |
| `ldap_config` / `ldap_group_roles` | LDAP 连接配置与组 → 角色映射 |
| `acl` / `locks` / `audit_log` | 权限、锁、审计 |

**元数据与内容字节分离**是本设计的基本原则：数据库里只存 32 字节哈希指针，真正的字节全在 CAS。

### 4.3 工作副本 `.vcs/`

见 `schema/wc.sql`。`wc.db`（SQLite）记录 `path, kind, base_rev, base_hash, state, mtime, size, conflict_id, lock_token, depth`；`pristine/` 按哈希缓存基线内容。

- 每个条目自带 `base_rev`，天然支持混合版本工作副本。
- `status` 先比 `mtime/size`，仅可疑文件重算哈希。**`mtime` 必须存纳秒**：秒级精度会让「同一秒内、字节数不变的改写」被快路径吞掉（改一行金额但长度不变，`status` 报干净，用户以为提交成功）。对时间戳精度不足的文件系统（FAT 等），用 `status --full` 强制全量哈希。
- `diff` / `revert` 完全离线，从 `pristine` 恢复；检出时同步写 `pristine`，所以断网也能看差异。
- 冲突不写标记文件，而是把 base/mine/theirs 三个哈希记入 `conflicts` 表，供 GUI 三栏解决。
- `wc_purged_paths` 缓存服务端裁剪标记，检出旧版本时给出友好提示而非悬空哈希错误。

## 5. 通信协议

完整契约见 `proto/repo.proto`（`package vcs.repo.v1`）。协议中不存在 `branch` / `tag` / `ref` 字段，`rev` 是唯一版本定位方式；`CheckoutRequest.rev` 表示按全局版本号检出历史快照，不是切换分支。服务分组：

| 组 | RPC |
| --- | --- |
| 元数据 | `GetHead`、`GetRevision`、`GetTree`、`GetLog` |
| 检出更新 | `Checkout`（流式）、`Update`、`FetchObjects`（双向流） |
| 提交 | `BeginCommit`、`PushObjects`、`FinalizeCommit`、`AbortCommit` |
| 锁 | `Lock`、`Unlock` |
| 容量治理 | `GetQuota`、`ListPurgeCandidates`、`EstimatePurge`、`Purge`、`GetGcStatus` |
| 用户体系 | 独立 `AuthService`：`Login`、`Register`、`List/Approve/RejectRegistration`、`RefreshToken`/`Logout`、`WhoAmI`、PAT 管理、LDAP 配置与连通性测试、用户启停与角色 |
| 仓库管理 | 独立 `RepoAdminService`：`RequestRepo`、`List/Approve/RejectRepoCreation`、`RequestRepoExpansion`、`List/Approve/RejectRepoQuotaRequest`、`GetStorageCapacity`、`CreateRepoDirect`（管理员直通）、`ListRepos`/`GetRepo`、`SetRepoStatus`；成员管理 `ListMembers`/`AddMember`/`RemoveMember`/`SetMemberRole`/`SearchUsers`（owner 自助） |
| 配额配置 | `Get/UpdateQuotaDefaults`（全局默认，仅 admin）、`Get/SetRepoQuota`（单仓库覆盖，仅 admin；owner 只读查看生效值）；扩容申请不填数字，固定 +10 GiB |

**两阶段提交**：对象先落 CAS（此时是孤儿，GC 可回收），只有 `FinalizeCommit` 才在单事务里分配版本号。因此断网或中断不会产生半个版本，支持断点续传，重复哈希可秒级跳过。

**传输分片与消息上限**：对象流按「32 个 / 4 MiB」双阈值攒批，判定在放入前做（否则 3 MiB + 3 MiB 会拼成 6 MiB 的单条消息）。单个对象超过 1 MiB（`vcs_grpc::CHUNK_BYTES`）时改走 `ObjectChunk` 分块：同一哈希切成连续编号的多条消息，最后一块带 `last`——**单文件大小因此没有上限**。小对象仍走 `ObjectBatch.objects`，未实现分块的实现会忽略 `chunks` 而报缺对象，不会写坏数据。消息上限（`MAX_MESSAGE_BYTES` = 32 MiB，服务端 `max_decoding/encoding_message_size` 与桌面端 `grpc.max_receive/send_message_length` 同值）只兜 `GetTree` 这类元数据大响应，与文件大小无关。

**全链路流式（2026-11-17）**：整份内容不进内存是硬约束，四段都按块处理——

| 环节 | 做法 |
| --- | --- |
| 服务端读 CAS | `ObjectStore::open` 返回 `Read`（raw 文件或 zstd 解码器），`Checkout`/`FetchObjects` 由 `ObjectStream` 每次读 1 MiB 一片边读边发 |
| 服务端写 CAS | `PushObjects` 把分块写进临时 spool 文件（`ChunkSpool`），收齐后 `push_objects_from_paths` 流式校验摘要 + `put_from_path`（一遍压缩、按「更小才压」定稿） |
| 客户端下载 | `downloadObjectsToSpool`/`fetchObjectsToSpool` 把分片直接写进 spool 目录（CAS 布局，首字节标记 0），JS 侧只有一个分片 |
| 客户端落盘 | `wc.checkout` 等入口拿到的是 spool 目录，native 用 `FileObjectStore` 打开，`stream_object_into` 同时写工作文件与 pristine 并流式校验哈希 |
| 客户端提交 | `pushFiles` 按 1 MiB 读文件推送，`call.write` 等回调再读下一片（不等回调 grpc-js 会排几十 MB）；摘要校验用原生 `hash_file` 流式算 |

`vcs import` 也改走 `put_from_path`（符号链接目标除外，本身很小）。只有「必须整份看」的入口保留内存读取，并加了体积闸门：行级 diff 超过 4 MiB 直接给「文件过大」提示，三方合并内容超过 8 MiB 不送进渲染进程。实测：64 MiB 文件检出期间常驻内存 +1.9 MiB、推送 +22.6 MiB（冒烟脚本 `npm run smoke:bigfile` 会断言这条）。

```
BeginCommit(base_rev, changeset, estimated_new_bytes)
  ← session_id + 缺失对象哈希清单 + quota_hint
PushObjects(stream) → 分块 + zstd
FinalizeCommit(session_id)
  ← rN+1 + 新 root_tree   或   OUT_OF_DATE / QUOTA_EXCEEDED
回写 wc.db / pristine，更新各条目 base_rev
```

统一错误码：`OUT_OF_DATE`、`PATH_CONFLICT`、`TREE_CONFLICT`、`PERMISSION_DENIED`、`QUOTA_EXCEEDED`、`CONTENT_PURGED`、`LOCKED`、`OBJECT_MISSING`、`INVALID_SESSION`。`QUOTA_EXCEEDED` 的响应中直接携带可清理目录清单，供客户端渲染一键入口。

用户体系另有 `UNAUTHENTICATED`、`INVALID_CREDENTIALS`、`ACCOUNT_PENDING`、`ACCOUNT_DISABLED`、`REGISTRATION_EXISTS`、`SETUP_TOKEN_INVALID`、`LDAP_UNAVAILABLE`、`TOKEN_EXPIRED`、`PASSWORD_POLICY_VIOLATION` 等错误码；成员门另有 `REPO_NOT_MEMBER`、`REPO_MEMBER_FORBIDDEN`、`REPO_OWNER_PROTECTED`、`USER_NOT_FOUND` 等，配额配置另有 `QUOTA_CONFIG_INVALID`。`Register` 是唯一的免认证写接口（`Login` 也算免认证入口），其余 RPC 均校验 JWT / PAT 与成员资格；`SETUP_TOKEN_INVALID` 编号保留但已不再使用。

## 6. 核心流程

- **checkout**：`GetHead` → 取目标 rev 的 `root_tree`（按稀疏路径前缀过滤；`Depth` 四态暂未启用）→ 按哈希批量拉缺失对象 → 写工作文件 + `wc.db` + `pristine`，全程可断点续传。稀疏规则存在 `wc.db` 的 `meta.sparse_rules`，见 §36。
- **status / diff**：纯本地，`imara-diff` 做行级 diff。
- **commit**：`Finalize` 内事务用 `SELECT head FOR UPDATE`（SQLite `BEGIN IMMEDIATE`）保证单写者；`head != base_rev` 返回 `OUT_OF_DATE`，否则 copy-on-write 构建新 `root_tree`、写 revision、一次提交。冲突路径上不会出现「半合并」状态。
- **update**：服务端算 tree diff，客户端做 base/mine/theirs 三方合并；树冲突（add/add、delete/modify 等）返回结构化错误，MVP 不自动解决。
- **revert**：从 `pristine` 恢复，不联网。

## 7. 一致性、并发与冲突

- 版本号递增与 revision 写入在同一事务内，读走 MVCC 快照。
- 对象写入幂等：临时文件 + 原子 rename，同名哈希重复写结果一致。
- 提交中断只留孤儿对象，由 GC 清扫，不影响版本链。
- 树冲突显式检测并返回结构化错误，不自动猜测用户意图。
- **已确认采用严格 `out-of-date` 拒绝**：`FinalizeCommit` 时 `head != base_rev` 直接返回 `OUT_OF_DATE`，服务端不自动合并非重叠路径；用户先 `update` 再提交。策略由 `vcs_core::CommitPolicy::StrictOutOfDate` 显式锁定。

## 8. 用户体系与认证

认证由**内建 `AuthService`** 提供，不以外部 OIDC 为主入口（外部 IdP 可作为后续可选扩展）。两类身份来源共存：

| 来源 | 凭证 | 开通方式 |
| --- | --- | --- |
| LDAP / AD | 企业目录，服务端不存用户密码 | 首次登录成功自动创建本地映射（JIT），组映射为角色 |
| 本地账号 | Argon2id 哈希 + 每用户随机 salt | **用户自助注册（当场设密码）→ 管理员审批 → 直接可登录** |

**用户字段固定为三项**：`username`（用户名，全局唯一）、`password`（仅本地账号，只存 Argon2id 哈希）、`display_name`（姓名）。不收集邮箱、手机号、头像等任何其它资料；LDAP 侧也只映射用户名与姓名。密码强度规则见 8.4。

### 8.1 状态机

```
自助注册（自带密码）→ PENDING ──管理员 approve──→ ACTIVE ──禁用──→ DISABLED
              │
              ├─ reject ──→ REJECTED
              └─ 超期 ────→ EXPIRED
空库首个注册 ──自动批准为 admin────────→ ACTIVE（注册时的密码立即可用）
LDAP 首次登录成功 ─────────────────────→ ACTIVE（免审批；首个目录用户自动 admin）
```

- `PENDING` / `REJECTED` / `EXPIRED` / `DISABLED` 一律不可登录，返回 `ERROR_CODE_ACCOUNT_PENDING` 等明确错误码，客户端给友好提示而不是反复报「密码错误」。
- 审批通过只放行、不选类型：通过即普通用户（读写权限按仓库授予，见 §35）。**密码在注册时就由本人设置并写库**：审批只是放行，不再有「先开通、后激活」两段式，也就没有一次性链接需要转交。
- **首位用户引导（本轮定稿）**：全库第一个账号自动成为 `admin`，无需审批、无需预置 bootstrap 管理员。注册与 LDAP 首次登录共用 `first_user_slot()`：在 `BEGIN IMMEDIATE` 写事务内判定「用户表为空且没有引导审计记录」，谁先提交谁拿走名额，跨 CLI / gRPC 进程互斥。引导记录落 `audit_log`（`user.first_admin.register` / `user.first_admin.ldap`），即便删掉首用户也不会让第二个人再抢注。
- 首位注册者同样在提交时设好密码：申请单直接 `approved`，注册完即可登录，不需要任何激活步骤。
- `init-admin` 降级为「可选的预置管理员 + 首位账号救援」：只在没有可登录管理员时可用；同名本地账号没有可用口令（旧流程遗留）时重置口令并提权，避免全库锁死。

### 8.2 自助注册与审批

- `Register` 为**免认证**接口，提交 `username`、`display_name`（姓名）、`password` 与申请理由；用户名唯一性、姓名长度、密码策略（8.4）都在服务端复核一次，不合规的申请直接拒绝且不落任何数据。不收集邮箱等其它资料。
- **空库首个 `Register` 自动批准为 `admin`**，响应里带 `auto_approved` / `granted_role`；第二个起仍回到 PENDING 审批链路。判定与 LDAP JIT 共用同一个事务名额（见 8.1）。
- 管理员用 `ListRegistrations` / `ApproveRegistration` / `RejectRegistration` 处理，拒绝必须填写原因；全部写入 `audit_log`。
- 审批通过后申请人直接用注册时的密码登录；未审批前密码不生效，登录返回 `ACCOUNT_PENDING` 而不是「密码错误」。旧流程遗留的无口令申请在审批时会被拒绝，提示对方重新申请。
- 防刷：按 IP / 用户名限流，可选验证码；申请默认 7 天有效，超期自动 `EXPIRED`。

### 8.3 LDAP 登录（已接入）

流程：服务账号 bind → 按 `user_filter` 搜索用户 DN → 查组 → 用该 DN 与用户密码再次 bind 校验 → JIT 建号 / 更新映射 → 签发 JWT。

- **分层**：目录协议在 `vcs-server/src/ldap.rs`（只管连接与 bind，不碰数据库），业务在 `ServerStore::login_ldap()`（只接收已验证的 `DirectoryUser`）。gRPC 把同步 bind 放进 `spawn_blocking`，因为 `ldap3` 的同步接口会自建 tokio runtime，不能在 async 线程里直接调用。这样集成测试可以注入假 `DirectoryUser`，不必真的起目录服务。
- 依赖 `ldap3 0.11`（`sync` + `tls-rustls`，纯 Rust TLS，跨平台一致）；默认用系统根证书校验，**从不调用 `set_no_tls_verify`**；连接与单次操作超时各 5 秒。连接池暂未做，每次登录一条连接。
- 用户名在拼入 filter 前按 RFC 4515 转义（`* ( ) \ NUL` 与非 ASCII 字节），防 LDAP 注入；`group_filter` 另外支持 `{dn}` 占位符。
- 必须 LDAPS 或 StartTLS，禁止明文 bind；服务账号只读、最小权限。
- `ldap_config.bind_password_enc` 用 `vcs_core::auth::seal_secret` 加密（HMAC-SHA256 keystream + encrypt-then-MAC，密钥取自 `server.secret` 并做域分隔），读取接口 `LdapPublicConfig` 恒不回传明文；`UpdateLdapConfig` 的 `bind_password` 留空表示沿用已存密码；`TestLdapConnection` 供管理员验证配置。
- **降级策略**：LDAP 不可用时，本地管理员与本地账号仍能登录，避免全员锁死；LDAP 登录返回 `ERROR_CODE_LDAP_UNAVAILABLE`，绝不退化成「校验通过」。用户不存在与口令错误统一返回 `INVALID_CREDENTIALS`，不泄露账号是否存在。
- **首次登录免审批（已定稿）**：LDAP 用户不走自助注册审批，bind 成功即 JIT 创建 `ACTIVE` 本地映射并写审计。**首个目录用户自动成为 `admin`**（与注册共用引导名额）；之后的组 → 身份映射由 `ldap_group_roles` 配置（只有 `admin` / `user` 两种取值），命中多条取最高、未命中 `user`，且**只在 JIT 建号时生效**——已有账号身份以本地为准，避免目录侧组调整把引导管理员悄悄降级。
- 目录侧只读取用户名（`attr_username`）与姓名（`attr_display_name`），不再读取邮箱属性；LDAP 账号不受 8.4 的本地密码策略约束，密码由目录服务自行管理。
- 仍待补：目录连接池、嵌套组解析、真机目录集成测试。当前自动化覆盖 filter 转义、配置校验、故障降级，以及注入 `DirectoryUser` 的 JIT / 首位规则 / gRPC 端到端首用户注册。

### 8.4 Token、凭证与密码策略

- 登录成功签发 HS256 JWT 放 gRPC metadata。默认有效期 12 小时；**桌面端登录固定请求 30 天长期会话**（`LoginRequest.remember_me=true`，登录页没有勾选框），服务端按次用 `TokenSigner::sign_with_ttl` 签发，不改全局 signer。CLI / Web 管理端 / 公共机器仍走 12 小时。`refresh_token` 字段保留但轮换 RPC 尚未实现，到期重新登录。
- `users.token_version`：管理员禁用账号或改角色时递增，JWT 携带该版本号，校验时比对，实现**即时失效**，不必等 token 自然过期。
- PAT 供 CLI/CI：创建时明文只返回一次，库里只存哈希；支持 scopes、过期时间与随时撤销。
- 存储：Argon2id + 每用户随机 salt；登录失败计数与临时锁定。注册时算好的哈希直接写 `users.password_hash`，服务端不保存任何明文口令。
- 客户端 token 存系统钥匙串（Electron `safeStorage`），不落明文文件；无加密能力时宁可不存，登录页提示「关闭应用后需要重新登录」。
- **30 天免登录的边界**：`settings.json` 只存密文 token 与 `sessionExpiresAt`，启动时先做本地到期判断，再用 `WhoAmI` 向服务端确认 token 仍有效，成功才直接进主界面。没有服务端会话表，撤销依旧只能靠 `token_version`（停用 / 改角色 / 重置口令）；桌面端没有「不记住」选项，只有拿不到加密能力时才退化为内存会话、不落盘。

**本地账号密码强度规则（硬约束）**：

| 条件 | 要求 |
| --- | --- |
| 长度 | ≥ 8 个字符（按 Unicode 标量值计） |
| 数字 | 至少 1 个 ASCII 数字 `0-9` |
| 大写字母 | 至少 1 个 `A-Z` |
| 小写字母 | 至少 1 个 `a-z` |
| 特殊字符 | 至少 1 个 ASCII 标点字符（对应 Rust `char::is_ascii_punctuation()`）；空格、字母、数字与非 ASCII 字符均不计入 |

- 校验实现放在 `vcs-core` 的 `validate_password()`（返回全部未满足项）与 `password_is_valid()`，服务端、CLI 与 Electron 主进程（经 napi-rs）复用同一份逻辑，不出现「前端宽松、后端严格」或反之。
- **服务端在 `Register` 及任何后续改密接口必须强制再校验一次**；客户端校验只用于实时提示，不作为安全边界。不满足返回 `ERROR_CODE_PASSWORD_POLICY_VIOLATION`，`Status.message` 列出具体缺失项。
- 该规则只约束本地账号；LDAP 用户的密码由目录服务管理，不在此校验。

### 8.5 权限分层

权限分两层，**成员资格是能否使用仓库的第一道门**：

| 层 | 载体 | 决定什么 |
| --- | --- | --- |
| 成员门（仓库级） | `repo_members` | 该用户是否为本仓库成员、属于哪个成员角色；**非成员一律不能检出、提交、更新或清理** |
| 路径门（可选细粒度） | `acl` | 成员在具体路径前缀上能做哪些操作；未配置时以成员角色为准 |

- `acl.subject` 统一为 `user:<id>` / `group:<ldap_group_dn>` / `role:<name>`；LDAP 组由 `ldap_group_roles` 映射，用于批量路径授权，但**不能替代成员资格**。
- 全局 `admin` 通过 `RepoAdminService` 执行审批、仓库状态变更与审计；若要"使用"某仓库（检出 / 提交），同样需要被 owner 加为成员，不自动获得全仓库访问权。
- 用户注册与仓库创建审批接口要求全局 `admin`；成员管理接口由 owner 自助调用（见 8.9）。
- 成员资格与路径 ACL 在 `BeginCommit` 与 `FinalizeCommit` **两次**校验，防止会话期间被移出成员列表仍完成提交。

### 8.6 其他安全要求

- 路径统一规范化防穿越；符号链接与大小写不敏感文件系统（macOS / Windows）单独检测。
- 对象大小与请求频率限流；登录、注册、审批、禁用、PAT 操作全量写审计日志；服务端 hook 一律不开放。
- 提交前可选密钥/隐私扫描，把误提交挡在入库之前。

### 8.7 客户端交互

客户端启动先显示**登录页**：用「本地账号 / LDAP 账号」两个 tab 切换账号类型（切到哪个按哪个登录，LDAP tab 不显示注册入口），只填用户名、密码——**默认按 30 天免登录签发，界面不再有勾选框**；成功后才切到主界面（工作副本 / 仓库 / 账号），已记住的会话在启动时静默恢复。注册入口在登录页：表单只有用户名、姓名、密码、申请理由四项，密码按 8.4 由服务端复核。
- **服务器地址不上界面**：默认地址由 `desktop/build-config.json`（或 `VCS_DEFAULT_TARGET`）在 `npm run build` 时生成 `dist/renderer/config.js` 注入安装包；登录页与主界面都不展示地址，只有一个齿轮图标 ⚙ 入口，点开才在面板里看到当前生效地址并改成 `host:port` 覆盖默认值。覆盖值存 `userData/settings.json`，「恢复默认」清除。换地址时本机旧凭证一并作废。
- 登录后的业务请求若返回认证类错误，界面自动退回登录页。管理员审批台在服务端 Web 管理端，桌面端不再提供。仓库列表只显示自己作为成员的仓库，并按「常用优先」排序（见 40）。
- 桌面端唯一的管理入口是**仓库拥有者**的「成员」页：只有 `RepoInfo.owner_user_id` 等于当前登录用户的仓库才出现这个 tab，可增删成员、调整角色、按用户名/姓名搜人；owner 那一行只显示「拥有者」标记，没有下拉也没有移除按钮。不是 owner 时这个 tab 与面板都不存在（不是置灰），服务端仍按成员门独立复核。成员角色只有两种可选：读写、只读。
- **「设置」页的容量卡片是只读信息**：任何成员都能看已用量、配额上限与来源；「申请扩容 +10 GiB」按钮只对 owner 出现，只读 / 读写成员没有这个入口，服务端也会拒绝非 owner 的扩容申请。

### 8.8 仓库创建与审批

仓库不再由运维随手创建：**任何 `ACTIVE` 用户都可提交创建申请，必须经管理员审批后才能使用**。未审批的申请只是一张单据，不分配 `repo_id`、不创建 CAS 目录、不能执行任何 `RepoService` 操作。

```
用户 RequestRepo → PENDING ──管理员 approve──→ 创建 repos(active) + CAS 目录 + owner 成员记录 → 可用
                      ├─ reject ──→ REJECTED（附原因）
                      └─ 超期 ──→ EXPIRED
管理员可 SetRepoStatus 将已激活仓库置为 DISABLED / ARCHIVED
```

- **申请单** `repo_creation_requests`：申请人、仓库名、期望 `repo_id`、用途说明、配额（服务端固定 10 GiB）、状态、审批人与决定、有效期。仓库名与 `repo_id` 全局唯一，命名限定小写字母 / 数字 / 连字符。
- **审批动作**：`ApproveRepoCreation` 不接受配额参数——管理员只回答「同意 / 拒绝」。通过后在**单事务**内插入 `repos`（状态 `active`、记录 `owner_user_id` 与来源申请）、写入 `repo_members` 的 owner 行、更新申请状态与审计日志。
- **初始化顺序**：先幂等创建 `repo/objects/` 目录（残留的孤儿目录由 GC 清理），再提交数据库事务；目录创建失败则事务不提交，申请保持 `PENDING` 可重试。绝不允许出现「有 `repos` 行但无目录」或「有目录但无 `repos` 行」的可使用状态。
- **owner 权限**：申请人自动成为该仓库 owner（`repo_members` 中 `role=owner`），可自行增删成员、调整成员角色与管理配额内空间；**其他用户默认无权限，必须被 owner 加入成员才能使用仓库**（见 8.9）。
- **管理员直通**：全局 `admin` 可用 `CreateRepoDirect` 直接创建已激活仓库，供首次部署、迁移与自动化测试使用，同样写审计日志；该入口按推荐默认保留（见第 15 章收口说明）。
- **RPC 校验**：`RepoService` 所有方法依次校验 `repos.status == active` → 调用者在 `repo_members` 中 → 成员角色允许该操作 → 路径级 `acl`；分别返回 `REPO_DISABLED` / `REPO_ARCHIVED`、`REPO_NOT_MEMBER`、`PERMISSION_DENIED`。`PENDING` 申请没有 `repo_id`，携带该 ID 的请求返回 `REPO_NOT_FOUND`，不向非申请人泄漏审批状态。
- **容量联动**：建库申请不填容量，服务端固定写入 `REPO_INITIAL_QUOTA_BYTES`（10 GiB）；要更多空间走 8.10 的扩容申请。

### 8.10 仓库扩容申请

**建库申请只回答「要不要建」，扩容申请只回答「加不加」，容量都不由申请人填写。**

| 环节 | 输入 | 结果 |
| --- | --- | --- |
| 提交扩容 | 仓库 + 可选说明 | 服务端读当前生效上限，按 `REPO_QUOTA_EXPANSION_STEP_BYTES`（10 GiB）算出目标值，写 `repo_quota_requests` |
| 审批通过 | 仅审批意见 | 单事务内 `repos.quota_bytes = 当前生效值 + 10 GiB`、更新申请、写审计 |
| 审批驳回 | 原因（可选） | 申请置 `REJECTED`，配额不变；没填原因 `decision_note` 落 NULL |

- **成员门**：只有仓库拥有者（`owner`）能提交扩容申请；只读 / 读写成员只能查看容量（生效上限、已用量与来源），不能申请扩容。同一仓库同时只允许一条 `PENDING` 申请，避免连点两下抬两档。
- **过期**：与建库申请同一套惰性过期机制（7 天 TTL），`PENDING` 到期自动置 `EXPIRED`。
- **磁盘依据**：审批人要判断的是宿主机还放得下吗，因此服务端提供 `GetStorageCapacity`（`statvfs` / `GetDiskFreeSpaceExW` 探测数据卷，仅 admin），管理端审批页直接展示「磁盘可用 / 总量」。审批时若可用空间小于本次增量，直接返回 `QUOTA_EXCEEDED` 并提示先清理——批了也写不进去。
- **审计**：`repo.expand.request` / `repo.expand.approve` / `repo.expand.reject` 三类动作都落 `audit_log`。

`init` 语义随之调整：申请审批通过生成空仓库（r0），owner 再用 `import` 从本地目录导入内容产生首个 revision，不再由 `init` 一步创建可用仓库。

### 8.9 仓库成员管理

**创建者（owner）自行管理成员，无需全局管理员介入；只有成员才能使用仓库。**

`repo_members` 以 (`repo_id`, `user_id`) 为唯一键，记录成员角色、`added_by` 与 `added_at`。owner 也作为一行存在，`repos.owner_user_id` 只是审批来源的冗余索引，两者在同一事务内写入。

| 角色 | 能力 |
| --- | --- |
| `owner` | 全部操作；增删成员、改成员角色、管理配额内空间；唯一、不可移除、不可降级（MVP 不做转让） |
| `maintainer` | 可增删 `writer` / `reader` 成员，不能改 owner 或增删 maintainer；可读写与清理（旧角色，客户端不再下发） |
| `writer` | 检出、提交、更新、路径级清理 |
| `reader` | 仅检出与查看历史 |

- **客户端只下发两种角色**：读写（`writer`）与只读（`reader`）。`maintainer` 不再作为可选项出现在桌面端的添加 / 改角色里；名单里若还留着旧 `maintainer`，桌面端如实显示并只允许改成只读 / 读写。成员管理的能力校验仍在服务端按角色复核。

- owner 用 `ListMembers` / `AddMember` / `RemoveMember` / `SetMemberRole` 管理；`SearchUsers` 按用户名查找可添加的 `ACTIVE` 用户，只返回用户名与姓名，不返回任何敏感信息。`maintainer` 只能增删低阶成员，越权返回 `REPO_MEMBER_FORBIDDEN`。
- 桌面端把这条自助路径做成仓库工作区里的「成员」tab（见 8.7），入口条件是 `owner_user_id == 当前用户`；`maintainer` 仍可通过 RPC / Web 管理端管理低阶成员，桌面端不为其显示这一页。
- 成员变更即时生效：移除成员时同步把该用户未完成的 `upload_sessions` 置为 `aborted`，`FinalizeCommit` 仍会二次校验成员资格兜底；所有成员变更写入 `audit_log`。
- `ListRepos` 只返回调用者作为成员且状态 `active` 的仓库；非成员调用 `RepoService` 返回 `REPO_NOT_MEMBER` 并提示联系 owner。
- 全局 `admin` 的管理通道（审批、状态变更、审计）不受成员门限制，但使用仓库仍需被 owner 加为成员。

## 9. 容量治理与空间回收

### 9.1 问题定义

典型场景：用户按年月创建 `202610`、`202611`、`202612`，创建 `202701` 时磁盘不足，希望自己删掉旧月份就能立刻腾出空间继续工作。

在朴素设计下这做不到：删除只是新增一个不含该路径的 revision，旧 tree 仍引用 blob，GC 认为它「可达」，磁盘一字节都不会少，下一次提交照样失败。因此需要的不是「删除功能」，而是一套**空间回收闭环**。

### 9.2 默认策略修正

原定的「历史永久保留」修正为：

> **revision 元数据永久保留，内容字节按路径 / 保留策略可裁剪。**

`log`、作者、时间、变更路径列表不丢；释放掉的正是占空间大头的内容字节。

### 9.3 独占大小与释放量预估

CAS 去重下，「目录有多大」与「删掉它能释放多少」是两回事。定义：

- **逻辑大小 logical_bytes**：该目录下所有文件字节之和（含被共享的对象）。
- **独占大小 unique_bytes**：仅被该目录可达、删除后可真正回收的对象字节之和。

空间面板按目录/月份展示 `unique_bytes`。任何清理操作先 `EstimatePurge` 做 dry-run，返回 `reclaimable_bytes` 与 `affected_revisions`，客户端展示「清理 202610 预计释放 12.4 GB，影响 3 个历史版本」，确认后才执行。用户无需理解 GC。

### 9.4 路径级裁剪（`purged_paths`）

**不能用「推进 `min_retained_rev` 砍掉整段历史」做主力**：那会连带抹掉 `202611`、`202612` 的历史，用户只删了一个月份却丢了全部历史。

正确做法：

1. 删除提交移除 HEAD 中的路径。
2. 在 `purged_paths` 写入该路径模式，状态 `ACTIVE`（或先 `PENDING` 进入宽限期）。
3. GC 做可达性遍历时，从所有 revision 的 `root_tree` 出发，但**跳过 `purged_paths` 匹配的条目**。
4. 只有被该路径独占的 blob 变为孤儿并回收；被其他月份共享的对象自动保留。

不重写历史、不改版本号、不影响其他目录；`unique_bytes` 与最终 `reclaimed_bytes` 天然对齐。旧 tree 中残留的悬空哈希不删除（tree 对象很小），检出旧版本遇到它返回 `CONTENT_PURGED`，由客户端给出「该内容已按容量策略清理」的提示。

按时间裁剪整段历史（`min_retained_rev`）仅作为可选保留策略，不是本场景主力。

### 9.5 异步 GC

标记-清扫可能很慢，一律异步执行：

- `Purge` 返回 `gc_job_id`，后台任务从 `gc_jobs` 表取状态。
- 标记阶段：遍历所有保留 revision 的 tree（跳过 purged 路径），生成可达哈希集合。
- 清扫阶段：删除 `objects` 中不在集合内的记录与对应文件，累计 `reclaimed_bytes`。
- 客户端通过 `GetGcStatus` 轮询/订阅进度与已释放量。
- 清扫采用「先标记待删、延迟物理删除」两段式，避免与正在进行的 `PushObjects` 竞态。

### 9.6 配额层级、配置与提交前预检

管理员可配置**全局默认配额**（对所有仓库生效）与**单仓库配额**（覆盖全局默认）。配额只有**一条线**：超过即拒绝提交，不分软 / 硬。

| 优先级 | 来源 | 说明 |
| --- | --- | --- |
| 1 | 单仓库显式值 `repos.quota_bytes` | 非 0 时优先；建库审批固定写 10 GiB，扩容审批每次 +10 GiB，或用 `SetRepoQuota` 事后调整 |
| 2 | 全局默认值 `system_settings` 的 `default_quota_bytes` | 仓库值为 0 时继承；管理员用 `Get/UpdateQuotaDefaults` 配置 |
| 3 | 系统内置兜底 `FALLBACK_QUOTA_BYTES`（100 GiB） | 两者都未配置时启用，保证任何情况下都有上限，避免空间无限膨胀 |

- **继承语义**：`repos.quota_bytes = 0` 表示「继承全局默认」；`SetRepoQuota(inherit=true)` 可清零恢复继承。改全局默认后，所有继承默认值的仓库**立即**按新阈值预检；改单仓库值只影响该仓库。
- **合法性**：只有「0（继承）」与「> 0（显式上限）」两种取值，不再存在软硬比例约束。审批流量不填数字：建库固定 10 GiB，扩容固定 +10 GiB。
- **只读可见**：owner 与成员可查看本仓库的生效配额及其来源（`QuotaSource`），但只有全局 `admin` 能修改；仓库空间不够时由 owner 走扩容申请（8.10），只读 / 读写成员只能看容量，由 admin 结合磁盘余量决定批不批。
- **审计**：全局默认与单仓库配额的每次变更写入 `audit_log`，记录改前 / 改后值、执行者与仓库。
- **管理端按 GB 填写**：Web 管理端的「直通新建 / 仓库详情配额 / 全局配额」三处输入框统一用 GB（1 GB = 1024³ 字节，可带小数，填 0 = 继承或未配置），换算在页面里做，HTTP / gRPC 接口传的仍是 `quota_bytes` 字节值，服务端契约不变。页面同时记住加载时的原文与原值：只要管理员没改这一栏，提交就原样回传原字节数，避免 GB 取整把历史值改掉。

**提交前预检**：把容量检查前移到 `BeginCommit`：

- 请求携带 `estimated_new_bytes`，服务端用**生效后的** `limit_bytes` 计算 `used + new > limit_bytes` 时返回 `QUOTA_EXCEEDED`。
- 错误响应附带 `ListPurgeCandidates` 结果（最老月份 + 各自 `reclaimable_bytes`）以及当前生效配额与来源，避免用户不知道该找谁调额度。
- 客户端直接渲染「清理 202610 可释放 12.4 GB → [一键清理] → [重试提交]」。
- 用量条按上限百分比变色（85% 起黄、95% 起红），只提示不拦截。

好处是避免「写到一半磁盘满、留下一堆孤儿对象」的脏状态。

### 9.7 自动清理已下线（2026-11-24）

`retention_policies` 整套移除：没有定时执行、没有按正则的批量裁剪、也没有任何「空间不够就自动删」的路径。

容量回收只剩两个入口，都必须有人明确发起：

- 用户在桌面端「设置 → 清理空间」里勾目录 / 文件，彻底删除（见 §45）；
- 仓库注销到期后，后台维护物理删除整个仓库（§44，这是仓库级生命周期，不是路径清理）。

理由：按目录正则自动删数据，规则写错一次就是不可逆的内容丢失；而真实的清理需求是偶发的、点名的。

### 9.8 没有宽限期，也没有撤销

`Purge` 只有一个语义：删除提交 + 写 `active` 裁剪标记 + 当场跑 GC。删完内容字节就没了，没有 7 天回收站，也没有 `RevertPurge`。

`Purge` 也接受 **HEAD 里已经不存在、只留在历史里的路径**：普通删除只是新增一个不含该路径的版本，
旧版本仍引用着内容，这类路径在检出树里根本看不到，却是「删了文件容量不降」最常见的来源。
这种调用不产生删除提交（HEAD 没变化），只写标记并跑 GC；路径在 HEAD 和历史里都不存在时直接拒绝，
避免写下一个永久跳过的黑洞前缀。已经被标记覆盖的路径不会重复写行，列表里也不再出现——
删完还显示会让人以为没生效，进而反复点同一次删除。

标记是永久的路径前缀，因此还有一条必须守住的边界：**同一个路径被重新提交时，旧标记要在同一个事务里作废**
（`commit.finalize` 里顺手删掉，并记一条 `purge.superseded` 审计）。否则新内容会被当成「已清理」，
下一轮 GC 直接把新 blob 删掉——这是数据丢失，不是空间治理。

`purged_paths` 仍然保留，作用变成审计与标记：GC 标记阶段靠它跳过已裁剪的路径，`ListPurgedPaths` 让人能查到「谁在什么时候删了什么」。老库里 `pending` / `reverted` 的历史行按原样留着（迁移只把 `pending` 收口成 `active`，否则这些路径会永远被 GC 跳过）。

### 9.9 存储布局：统一共享 CAS

已确认**全仓库只使用单一共享 CAS**（`SHARED_CAS`），不提供按月份分区隔离（`PARTITIONED`）布局：`objects/` 是唯一对象池，所有目录、所有月份、所有历史版本共用同一份内容并按哈希全局去重。删除 `202610` 这类月份目录后，空间释放完全依赖 9.4 的路径级裁剪与 9.5 的异步 GC。

收益是按月归档中大量重复的模板、附件只存一份。代价有两点，方案里明确补齐：

| 代价 | 缓解措施 |
| --- | --- |
| 引用会跨目录「外溢」，删一个目录能释放多少不再等于它的逻辑大小 | `EstimatePurge` 在 GC 标记阶段构建反向引用集合，精确计算 `unique_bytes` 并缓存进 `quota_usage`；`shared_paths` 列出被别处共享、不会被回收的部分，使 dry-run 预估与实际释放量对齐 |
| GC 需扫全库可达性，不能靠删分区 O(1) 完成 | 异步任务 + `GetGcStatus` 进度可查；按 `first_seen_rev` 分批做增量标记；`objects.pending_delete` 两段式清扫避免与并发上传竞态；低峰执行，不阻塞提交 |

`v_cas_usage` 提供全库单行容量统计供 `GetQuota` 使用，`quota_usage` 按路径缓存独占大小供空间面板展示。schema 中不再保留 `storage_layout`、`objects.bucket`、`v_bucket_usage` 等布局选择或分桶字段。

容量治理主线始终是 9.4～9.8 节的裁剪与 GC；当前范围既不引入外部对象存储，也不引入分区布局。

### 9.10 用户交互闭环

```
创建 202701 → BeginCommit → QUOTA_EXCEEDED
   ↓ 响应携带候选：202610 可释放 12.4 GB
设置 → 清理空间 → 勾 202610 → 彻底删除
   ↓
彻底删除：删除提交 + 裁剪标记 + 当场 GC
   ↓ 容量立刻回落，本地工作副本下次更新时按服务端删除处理
重试提交 202701 → 成功
```

全程不需要用户理解 revision、CAS、GC，也不需要登录服务端敲命令。区别只在于：**按下删除键的人必须知道自己在删什么**。

### 9.11 权限与审计

清理同样要过 8.5 的两道门：调用者必须是仓库成员（`writer` / `maintainer` / `owner`），再由路径级 ACL 判断是否对自己的目录持有 `purge` 权限；非成员返回 `REPO_NOT_MEMBER`。成员即可自助完成，无需全局管理员介入。所有 `Purge`、GC、配额变更与成员变更写入 `audit_log`，记录执行者、路径、释放量、原因。

### 9.12 与备份、加密擦除的关系

主库 GC 后，离线备份与灾备快照中仍可能残留已清理数据。若只是空间问题可接受；若涉及敏感数据，按第 10 章采用加密擦除，让所有副本中的密文同时失效。

## 10. 删除语义与数据擦除

| 层次 | 行为 |
| --- | --- |
| 逻辑删除（默认） | 新增 revision，旧版本仍可检出；不释放空间 |
| 容量清理（第 9 章） | 用户选定的路径：删除提交 + 裁剪 + 当场 GC，释放内容字节，元数据保留；不可撤销 |
| 历史重写 `purge --path` | 离线重放生成新仓库，跳过目标路径，版本号与工作副本全部失效 |
| 加密擦除 | 每个敏感对象独立 DEK 加密，删除密钥即不可读；不动版本号，备份中密文自动失效 |
| 删除整个仓库 | 连同 `metadata.db`、`objects/`、全部备份一起销毁 |

建议：MVP 只实现逻辑删除 + 普通 GC，文档明确「删除是可回滚的历史事件，不是数据擦除」；但第一天就预留 `ObjectCodec` 可插拔加密层、对象引用可重建、`purge` 管理员权限与审计，避免事后补救成本极高。

## 11. 工程结构

```
svn-next-ai/
├── docs/design.md               本方案
├── proto/repo.proto             gRPC 契约（唯一协议真源）
├── schema/
│   ├── server.sql               服务端元数据 DDL（22 个表 / 视图）
│   └── wc.sql                   工作副本 wc.db DDL（7 个表）
├── crates/
│   ├── vcs-core/                共享核心
│   │   ├── hash.rs              blake3 地址、hex、objects/ab/cdef… 分片路径
│   │   ├── tree.rs              树对象规范编码、自底向上组装、扁平化、全树遍历
│   │   ├── store.rs             FileObjectStore：tmp→原子 rename、zstd、幂等写入
│   │   ├── auth.rs              Argon2id、HS256 JWT、PAT/CSPRNG
│   │   ├── wc.rs                工作副本：检出、离线 status / diff、pristine 缓存
│   │   └── lib.rs               领域类型、ObjectStore 契约、错误码、配额解析
│   ├── vcs-proto/               build.rs 用 tonic-build + protoc-bin-vendored 生成 gRPC
│   ├── vcs-server/              lib（ServerStore 业务层），无独立 bin
│   ├── vcs-grpc/                网络层 lib：三个 service 的实现 + serve()，无独立 bin
│   ├── vcs-napi/                Node 原生模块：把 vcs-core 的工作副本语义交给 Electron
│   └── vcs-cli/                 唯一二进制 `vcs`：客户端命令 + `serve` + `server info`
├── desktop/                     Electron 客户端
│   ├── src/main/client.ts       gRPC 传输层（@grpc/grpc-js + proto-loader）
│   ├── src/main/wc.ts           工作副本 → napi 的类型化包装（不实现任何语义）
│   ├── src/main/flow.ts         闭环编排（检出 / 更新 / 两阶段提交 / 还原）
│   ├── src/main/index.ts        主进程 IPC：唯一发起网络与文件操作的地方
│   ├── src/main/settings.ts     连接信息（明文）与凭证（safeStorage 加密）持久化
│   ├── src/preload/index.ts     类型化 API（统一 Envelope 返回）
│   ├── src/renderer/            界面（无 Node 权限，只能经 preload 调用）
│   ├── native/vcs-napi.node     napi 构建产物（gitignore，由 npm run build:native 生成）
│   ├── electron-builder.yml     打包配置（未签名，内部试用）
│   └── scripts/
│       ├── build-native.cjs     cargo build + 改后缀，不引 @napi-rs/cli
│       ├── stage-assets.cjs     把 proto 复制进 desktop/ 以便随包分发
│       └── smoke-single-user.cjs  起真服务端的全链路冒烟
└── .github/workflows/
    ├── ci.yml                   三平台 CI + 契约校验 + CLI/桌面端冒烟
    └── release.yml              三平台未签名打包（打 tag 时发 Release）
```

M0 阶段 Rust workspace 保持零外部依赖、可离线 `cargo check`；M1 引入外部依赖并结束该状态，这是刻意的阶段边界：**契约评审与编译工具链解耦**，proto 作为纯文本可先评审通过，再生成代码。

### 11.1 vcs-proto：契约即代码

`proto/repo.proto` 是唯一真源，`vcs-proto` 只做代码生成，不含任何业务逻辑。生成物同时提供服务端 trait 与客户端桩（`repo_service_server` / `repo_service_client` 等 6 个模块，133 个消息、14 个枚举）。

配套 `crates/vcs-proto/tests/contract.rs` 把已对外承诺的内容钉死：

- 34 个错误码的数值（客户端按数值分支，编号只能新增不能复用），M1 追加 `ERROR_CODE_IO_ERROR = 35`；
- 三个 service 的客户端桩必须存在（服务被误删会编译失败）；
- 契约里不得出现 `branch` / `tag` 字段（守住「无分支与标签」）。

### 11.2 服务端存储根目录

```
<server-root>/server.db       SQLite，由 schema/server.sql 初始化（WAL + 外键开启）
<server-root>/server.secret   JWT 签名密钥，0600
<server-root>/objects/        共享 CAS
<server-root>/tmp/            原子写入暂存区，启动时清理 .part 残留
```

M1 只有本地直连形态（CLI 直接打开这个目录），目的是先把版本语义跑对；M3 起多了 gRPC 网络入口。两者（以及运维工具）打开的是同一个存储根目录。

原先是三个独立二进制 `vcs` / `vcs-grpc` / `vcs-server`，部署时要分发三份、还容易把 `--root` 与 `--store` 指到不同目录。现合并为**唯一可执行文件 `vcs`**，用子命令区分：

```bash
vcs --store /srv/vcs serve --listen 127.0.0.1:50051   # 常驻 gRPC 服务，默认只绑本机
vcs --store /srv/vcs server info                      # 一次性运维：看布局、对象数、字节数
vcs --store /srv/vcs import reports ./src -m "初始导入"  # 本地直连的客户端命令
```

`--store` 是全局参数（环境变量 `VCS_STORE`），所有子命令共用，从根上消除了目录错配。业务层仍在 `vcs-server` lib、网络层仍在 `vcs-grpc` lib，只是不再各自带 bin；`vcs serve` 在 `vcs-cli` 里建 tokio runtime 后调 `vcs_grpc::serve`。对外暴露公网请在前面加 TLS 网关（gRPC over TLS 或反向代理），本阶段不做内置 TLS。

### 11.3 CLI 命令（M1 + M2 + M3）

| 命令 | 对应 gRPC | 说明 |
| --- | --- | --- |
| `vcs serve` | 承载三个 service | 常驻服务；`--listen` / `--maintenance-interval` 只对该子命令生效 |
| `vcs server info` | 无（本地运维） | 一次性打印存储布局、对象数、压缩后大小、是否已初始化 |
| `vcs init-admin` | `BootstrapAdmin` | 可选：没有可登录管理员时预置 / 救援管理员；已有管理员则拒绝 |
| `vcs login` / `logout` | `Login` | token 缓存于 `~/.vcs/credentials.json`，0600；`--ldap` 走目录 bind |
| `vcs repo-create` | `CreateRepoDirect` | 管理员直通建库，写审计 |
| `vcs user-create` | `ApproveRegistration` 建号段 | 管理员建 ACTIVE 账号 |
| `vcs member-add` / `member-list` | `AddRepoMember` / `ListRepoMembers` | 按角色矩阵校验 |
| `vcs import` | `BeginCommit` + `PushObjects` + `FinalizeCommit` | 全量目录导入，自动识别增删改 |
| `vcs commit` | `BeginCommit` + `PushObjects` + `FinalizeCommit` | **M2**：提交工作副本；冲突未解决直接拒绝；失败自动 `AbortCommit` |
| `vcs update` | `GetChanges` | **M2**：把服务端新版本合并进工作副本，产出冲突元数据 |
| `vcs revert` | 无（纯本地） | **M2**：从基线恢复，清冲突；未受控文件不删 |
| `vcs checkout` | `Checkout` | 可指定 `-r` 检出历史版本 |
| `vcs log` | `GetLog` | 含每版本变更清单 |
| `vcs status` / `diff` | 无（纯本地） | 完全离线，不访问服务端 |
| `vcs cat` | `GetFile` | 输出指定版本文件内容；内容已裁剪时返回 `CONTENT_PURGED` |
| `vcs info` | `GetQuota` | 文件数、逻辑大小、**本仓库**占用（含历史、跨仓库不共享计量，见 §43）、生效配额与来源 |
| `vcs estimate` | `EstimatePurge` | **M2**：dry-run，给出可释放 / 共享 / 影响版本数 |
| `vcs purge` | `Purge` | **M2**：删除提交 + 路径裁剪标记 + GC（`--immediate` 立即释放） |
| `vcs gc` / `gc-status` | `GetGcStatus` | **M2**：手动全库回收 / 查任务进度 |
| `vcs purged` | `ListPurgedPaths` | **M4**：彻底删除记录（审计用，内容已回收） |
| `vcs maintenance` | 无（系统任务，无 RPC） | **M4**：手工触发「转正到期清理 + 全库 GC」，与 `vcs serve` 定时任务同一入口 |
| `vcs candidates` | `ListPurgeCandidates` | **M2**：按独占大小排序的可清理目录 |
| `vcs register` | `Register` | **M3**：免登录自助注册（用户名/姓名/密码/理由，密码留空则交互输入）；**空库首个账号自动批准为 admin，注册完即可登录** |
| `vcs ldap-config` / `ldap-show` / `ldap-test` | 本机运维（无 RPC） | 加密保存目录配置 / 回显（不含密码）/ 测试服务账号 bind |
| `get` / `update` / `test` LDAP 配置 RPC | `GetLdapConfig` / `UpdateLdapConfig` / `TestLdapConnection` | 仅管理员；桌面端「目录设置」走这三个接口 |
| `vcs register-list` | `ListRegistrations` | **M3**：管理员查看申请（可按状态过滤） |
| `vcs register-approve` | `ApproveRegistration` | **M3**：通过审批并激活账号（密码由申请人注册时设置） |
| `vcs register-reject` | `RejectRegistration` | **M3**：驳回，原因可选 |
| `vcs repo-request` / `repo-request-list` | `RequestRepo` / `ListRepoCreations` | **M3**：任何 ACTIVE 用户可申请建库；容量固定 10 GiB，普通用户只看自己的申请 |
| `vcs repo-approve` / `repo-reject` | `ApproveRepoCreation` / `RejectRepoCreation` | **M3**：管理员只决定同意或拒绝，单事务建库 + owner + r0 |
| `vcs repo-expand` / `repo-expand-list` | `RequestRepoExpansion` / `ListRepoQuotaRequests` | **M3**：固定 +10 GiB，仅成员可申请；列表带数据盘可用空间 |
| `vcs repo-expand-approve` / `repo-expand-reject` | `Approve/RejectRepoQuotaRequest` | **M3**：管理员审批，可用空间不足时拒绝审批 |
| `vcs pat-create` / `pat-list` / `pat-revoke` | `CreatePat` / `ListPats` / `RevokePat` | **M3**：明文只返回一次，撤销即时生效 |
| `vcs login --pat` | `Login`（凭证校验段） | **M3**：CI 用令牌登录，不必把密码写进脚本 |
| `vcs repo-list` | `ListRepos` | **M3**：只列出自己参与的仓库 |
| `vcs member-remove` / `member-set-role` | `RemoveMember` / `SetMemberRole` | **M3**：按角色矩阵校验，owner 受保护；变更立刻作废在途提交 |
| `vcs repo-quota` | `SetRepoQuota` | **M3**：管理员核定单仓库配额，`--inherit` 恢复继承 |
| `vcs repo-status` | `SetRepoStatus` | **M3**：active / disabled / archived；非 active 时读写全拒 |


## 12. 里程碑与验收

| 阶段 | 产出 | 验收 | 状态 |
| --- | --- | --- | --- |
| M0 | proto 契约、server/wc schema、workspace 与 Electron 骨架、CI | 契约评审通过；`cargo check` 通过；proto 语法校验通过 | ✅ 完成 |
| M1 | 只读闭环：管理员直通创建仓库 + `import`（本地目录）、`checkout`、`log`、离线 `status/diff`；**bootstrap 管理员 + 本地登录 + JWT 校验** | CLI 可用管理员账号完成检出与状态比对 | ✅ 完成（另加：成员门、两级配额预检、gRPC 代码生成、13 个服务端集成测试） |
| M2 | 写闭环：`commit` / `update` / `revert` / 冲突元数据；**GC 基础**（可达性标记、独占大小、dry-run） | 真实仓库跑通提交更新闭环；`EstimatePurge` 预估值与实际释放量误差可解释 | ✅ 完成（COW 树变更、两阶段提交、冲突三哈希、路径裁剪 + 标记清扫 GC；93 个测试） |
| M3 | 工程化：**LDAP 登录 + 自助注册审批 + 仓库创建审批 + 成员门与 owner 成员管理 + 全局/单仓库配额配置 + PAT**、组角色映射、ACL 与锁、配额预检、一键 `Purge`、大文件分块续传、GC、备份 | 注册与仓库申请两条审批链路均跑通；非成员无法检出/提交；改全局默认后继承仓库立即按新阈值预检、单仓库覆盖优先 | 进行中：**自助注册（含首位用户自动管理员，注册即设密码）+ 审批 + LDAP 登录 / JIT 建号 / 组角色映射 / 三个配置 RPC + 仓库申请审批 + PAT（含 scope 收窄）+ gRPC 服务层 + 成员/配额/仓库状态治理已落地**；ACL、锁、目录连接池待做 |
| M4 | Electron GUI：登录/注册、新建仓库向导与审批台（用户 + 仓库）、仓库设置页成员管理、admin 配额配置页、空间面板、检出向导、变更列表、diff、提交、历史、三栏冲突、打包自动更新 | 三平台安装包可用 | 进行中：**提交 / 更新 / 冲突三栏合并 + 注册审批 + 建库审批 + 成员管理 + 空间治理 / 回收站 / 保留策略（含自动执行）/ 配额设置 + 后台维护 + 打包（本地 + GitHub Actions 三平台未签名）已落地**（工作副本走 napi 复用 `vcs-core`）；代码签名与自动更新按「内部试用」定位暂不做 |
| M5 | 可选 AI 辅助：提交信息生成、变更摘要、冲突解释，服务端可插拔接口 | 不侵入核心协议 | 待开始 |

CLI 先行、GUI 后置，目的是先用最低成本验证版本语义是否正确。

## 13. 测试策略

- Rust 单元测试；`proptest` 覆盖分块与三方合并。
- 内存服务端集成测试，覆盖 `OUT_OF_DATE`、并发提交、中断续传。
- `cargo-fuzz` 打协议解析与路径规范化。
- 审批状态机单测：状态转换、仅 `ACTIVE` 可登录、审批前后密码是否可用。
- 密码策略单测：长度边界（7 / 8 位）、四类字符各自缺失、特殊字符集合（ASCII 标点计入，空格与非 ASCII 不计入）、客户端与服务端共用同一份校验函数。
- 仓库审批集成测试：`PENDING` 申请无 `repo_id` 且任何 `RepoService` 调用返回 `REPO_NOT_FOUND`；审批事务原子性（`repos` + owner 成员记录 + 申请状态 + 审计同时成功或同时回滚）；重复审批幂等；`DISABLED` / `ARCHIVED` 仓库拒绝读写。
- 成员门集成测试：非成员调用 `RepoService` 一律 `REPO_NOT_MEMBER`；`reader` 提交被拒；owner 不可移除或降级；`maintainer` 不能增删 `maintainer`；成员被移除后未完成的 `BeginCommit` 在 `FinalizeCommit` 被拒；`ListRepos` 不列出非成员仓库。
- 首位用户引导专项：空库首个注册自动批准为 admin、第二个仍 PENDING；首个 LDAP 登录为 admin、之后按组映射；两条入口共用名额（注册先 / LDAP 先各一条）；引导审计记录防止删号重抢；`init-admin` 救援未激活的首位账号；gRPC 端到端验证 `RegisterResponse` 新字段与「未配置目录时返回 `LDAP_UNAVAILABLE`」。
- LDAP 单测覆盖 filter 转义防注入、TLS URL 生成、配置校验、bind 密码加密落库（明文不落盘 / 不回传）、故障降级；真机目录集成测试（mock bind / 组查询）与连接池仍待补。
- JWT 即时失效：禁用用户或改角色后旧 token 被拒；PAT 明文只返回一次、只存哈希、撤销立即生效。
- GC 专项：构造共享对象、裁剪路径、验证「共享对象不被误删」与「独占对象全部回收」。
- 配额层级单测与集成：继承 / 覆盖 / 兜底三种来源、软阈值 85% 推导、非法配置校验；改全局默认后继承仓库的 `BeginCommit` 立即按新硬阈值拒绝，单仓库覆盖不受全局默认变化影响。
- 三平台 CI（macOS / Windows / Linux）；Electron 端 Playwright E2E。

## 14. 风险与对策

| 风险 | 对策 |
| --- | --- |
| napi-rs 三平台预编译产物 | 已确定采用原生模块；CI 三平台 matrix + prebuild 缓存 + 按架构分发 `.node` 产物，不引入 sidecar 备选 |
| 企业网络拦截 HTTP/2 / gRPC | 保留 HTTPS/1.1 + JSON/chunked 兼容传输层，与业务逻辑解耦 |
| Windows 文件锁 / 长路径 / 大小写 | 临时文件原子 rename、`\\?\` 前缀、统一路径规范化 |
| 大二进制文件 | FastCDC 分块去重，避免整文件重传 |
| GC 与并发写入竞态 | 标记待删与物理删除两段式，清扫前检查会话引用 |
| 备份中残留已清理数据 | 敏感场景启用加密擦除；归档场景在文档中明确告知 |
| SQLite 单机写并发 | `BEGIN IMMEDIATE` + 单写者；WAL 模式提升读并发 |
| LDAP 服务不可用 | 本地管理员与本地账号可独立登录；LDAP 请求返回 `LDAP_UNAVAILABLE`，绝不降级为「校验通过」 |
| LDAP 注入 / 明文 bind | 用户名拼入 filter 前按 RFC 4515 转义；强制 LDAPS/StartTLS 与证书校验；服务账号只读最小权限；连接与操作各 5 秒超时（连接池待补） |
| 首位用户名额被抢注 | `BEGIN IMMEDIATE` 事务内原子判定 + 引导审计记录，跨 CLI / gRPC 进程互斥；名额只发一次，删号也不会重发；部署方可先用 `init-admin` 预置管理员关闭这个入口 |
| 自助注册被刷 / 审批积压 | 注册接口按 IP 与用户名限流、可选验证码；申请 7 天过期；管理员审批台与待办提醒；首位账号自动批准后即由本人承担审批 |
| 仓库审批积压导致无法开通 | 申请 7 天过期 + 管理员待办提醒；全局 `admin` 可用 `CreateRepoDirect` 应急直通并写审计；审批台按提交时间排序 |
| 审批与目录创建不一致 | 先幂等创建 `objects/` 再提交事务，失败保持 `PENDING` 可重试；孤儿目录由 GC 清理；启动时扫描并修复不一致状态 |
| 弱密码 / 客户端校验被绕过 | 密码策略在 `vcs-core` 单一实现；服务端 `Register` 强制再校验并返回 `PASSWORD_POLICY_VIOLATION`；客户端校验仅作实时提示 |
| 成员被移除后仍完成提交 | 成员资格在 `BeginCommit` 与 `FinalizeCommit` 两次校验；移除时将其未完成的 `upload_sessions` 标记为 `aborted` |
| owner 误操作导致仓库无人可管 | owner 行不可移除、不可降级、不可被 maintainer 改动；MVP 不做所有权转让；变更全部写审计日志 |
| 配额继承被误解 / 两级配置冲突 | 生效优先级由 `vcs-core::resolve_effective_quota()` 单一真源决定；`GetRepoQuota` 同时返回显式值、全局默认与生效来源；`hard > 0` 且 `soft <= hard` 强校验；每次变更写审计日志 |
| 配额拒绝却已写盘 | 提交分两遍：第一遍只算地址，预检通过才落盘。单测 `rejected_import_writes_nothing_to_the_object_pool` 守住 |
| 整目录全量提交的扫描成本 | M1 一次提交读两遍盘（算地址 + 落盘），大目录下 I/O 翻倍；M2 引入 `BeginCommit` 会话与客户端侧变更列表后只推送真正变化的路径 |
| 共享 CAS 下 `unique_bytes` 算不准 | 配额预检用乐观估计（可能误拒，不会误放）；M2 的 GC 标记阶段用反向引用集合精算，并在 `EstimatePurge` 里给出可解释的误差 |

## 15. 决策记录

### 已定

| 决策 | 结论 |
| --- | --- |
| 版本控制逻辑实现位置 | 单一 Rust `vcs-core`，客户端经 napi-rs 复用 |
| 对象模型 | 不可变完整 tree 快照 + 全局递增 rN，非 Git DAG |
| 提交协议 | 两阶段 `BeginCommit` → `PushObjects` → `FinalizeCommit` |
| 删除默认语义 | 逻辑删除；历史元数据永久，内容按策略可裁剪 |
| 容量回收主力机制 | 路径级 `purged_paths` 裁剪 + 异步 GC，非整段历史裁剪 |
| **存储布局** | **统一共享 CAS（`SHARED_CAS`）**，不提供 `PARTITIONED` 分区隔离 |
| **SVN 历史导入** | **不做**。不兼容 SVN 协议，不提供 `svn dump` 导入 |
| **服务端内容存储** | **本地文件系统 CAS**（`repo/objects/`）+ 单机 SQLite；不引入 S3 / MinIO / Postgres |
| **提交冲突策略** | **严格 `out-of-date` 拒绝**，`head != base_rev` 返回 `OUT_OF_DATE`，不做服务端自动合并 |
| **客户端绑定方式** | **napi-rs 原生模块**，不采用 sidecar 进程 |
| **分支与标签** | **不提供**。无 `branch` / `tag` / `ref`，也不用目录约定模拟；单一线性主干，版本定位只用 `rN` |
| **认证方式** | **内建 `AuthService`**：LDAP（LDAPS / StartTLS）+ 本地账号，不以外部 OIDC 为主入口 |
| **自助注册** | **除全库首位用户外需管理员审批**：`PENDING → ACTIVE`（或 `REJECTED` / `EXPIRED`），注册时自设的密码在审批通过后立即可用 |
| **首位管理员** | **第一个注册或第一个 LDAP 登录成功的用户自动成为 `admin`**，免审批，两条入口共用同一事务名额且只发一次；`init-admin` 降级为可选预置 / 救援通道 |
| **仓库创建** | **用户申请 + 管理员审批**：`PENDING → APPROVED` 后才分配 `repo_id`、创建 CAS 目录并置为 `ACTIVE`；未审批不可检出或提交 |
| **用户字段** | **仅用户名、密码、姓名三项**；不收集邮箱、手机号等其它资料 |
| **密码策略** | **≥ 8 位且同时含数字 / 大写 / 小写 / 特殊字符**；`vcs-core` 单一实现，服务端 `Register` 强制校验，LDAP 账号豁免 |
| **初始密码交付** | 用户在注册表单里自己设置密码，服务端不生成、不转交任何初始口令；不做邮件通知 |
| **仓库成员** | **创建者（owner）自行管理成员，只有成员能使用仓库**；`repo_members` 是准入第一道门，ACL 是可选的路径级细粒度层 |
| **全局管理员边界** | `RepoAdminService` 的审批/状态/审计不受成员门限制，但检出、提交等使用操作仍需被加为成员 |
| **配额层级** | **管理员配置全局默认 + 单仓库覆盖**；优先级 单仓库显式值 > 全局默认 > 内置兜底；owner 与成员只读查看生效值及来源 |

### 已按推荐默认定稿（2026-11-10，M0 收口）

原两项待确认按此前给出的推荐默认落地，如需调整只需改一处分支 / 一个编译开关，不影响 M0 契约：

1. **LDAP 用户首次登录免审批**：企业目录已是可信身份源，登录成功即自动生成 `ACTIVE` 映射并写审计日志。若要求全员审批，改为落到 `PENDING`。
2. **保留 `CreateRepoDirect` 管理员直通入口**：供首次部署、迁移、自动化测试与审批积压应急，所有直通创建写审计日志。若要求严格全员审批，可在编译期关闭该 RPC。

**M0 契约层至此无悬项。**

### M1 实施中新增的决策（2026-11-10）

这些是写代码时才暴露、原方案没有覆盖到的点，逐条记录以免后来者重新踩一遍：

| 决策 | 结论与理由 |
| --- | --- |
| 提交分两遍扫描 | **先只读算地址、配额预检通过后才写 CAS**。原实现「边扫边写」，结果被配额拒绝的提交在盘上留下 50 KB 孤儿对象——拒绝本身成了把磁盘填满的途径。第二遍写入时复用第一遍的哈希，已存在对象跳过。 |
| `status` 快路径用纳秒 mtime | 秒级精度会把「同秒内、等长改写」判成未修改（实测：`收入 100` → `收入 120` 后 `status` 报干净）。文件系统时间戳精度不足时用 `status --full` 兜底。 |
| `revisions.author` 存用户名 | 原设计只写 `user_id`，导致 `log` 输出一串随机 ID。用户名在系统内唯一且不可改，直接可读，审计仍用 `user_id`。 |
| 新增错误码 `IO_ERROR = 35` | 客户端需要区分「业务拒绝」（可引导自助处理）与「服务端故障」（应重试）。业务错误码 1–34 保持不变。 |
| 空提交不分配版本号 | `import` 内容与上一版完全一致时返回 `no_changes` 并保持 `head_rev` 不变，避免历史被空提交灌满。 |
| 对象的物理大小以目录为准 | `vcs info` 的「对象池占用」直接遍历 `objects/` 求和，而不是 `SUM(objects.stored_size)`：索引表可能因历史原因缺行，磁盘字节数永远是事实。实测 500 字节 / 9 个对象与 `find | stat` 完全一致。 |
| 检出时同步写 `pristine` | 让 `diff` 真正离线可用，而不是依赖本地能否访问服务端。代价是工作副本多一份基线缓存，由 `pristine.ref_count` 管理回收。 |
| 成员管理 API 提前到 M1 | 成员门写在每个 `RepoService` 入口上，但没有第二个用户的测试等于没测。`create_user` / `add_member` / `list_members` 三条 API + 集成测试提前落地，owner / maintainer / writer / reader 的角色矩阵由 `vcs-core::RepoMemberRole::can_assign` 单一真源判定。 |

### M2 实施中新增的决策（2026-11-10）

写 M2 时暴露、且原方案没有明确写死的点：

| 决策 | 结论与理由 |
| --- | --- |
| 树变更用 copy-on-write | `apply_changes` 只重写变更路径经过的目录，其余子树复用哈希。有测试直接断言「改 202611 后 202610 的文件哈希不变」——否则「不可变完整快照」撑不住高频提交，写入量会随仓库规模线性增长。 |
| 冲突只存三哈希，不写标记文件 | base / mine / theirs 进 `conflicts` 表，本地文件保留用户当前内容。好处是工作目录里不出现 `.mine` / `.theirs` 之类垃圾，GUI 三栏与 CLI 读同一份元数据。 |
| 冲突未解决一律拒绝提交 | 宁可挡住也不猜用户想留哪一边。`add/add` 与 `delete/modify` 归为**树冲突**，不自动合并；`modify/modify` 归为**内容冲突**。 |
| `update` 从「最旧条目版本」取差异 | 混合版本下，被 `revert` 回旧基线的条目仍停在旧 `base_rev`。只看 `head_rev` 会得出「已是最新」，那部分差异永远拉不回来（实测踩到：revert 后 `update` 报「已是最新 r3」，但文件内容还是 r2 的）。 |
| 从旧版本重算差异要跳过「已应用」条目 | 同上场景会把已铺好的 `Add` 条目重新当成新增，制造假的 `add/add` 冲突。规则：条目 `base_rev >= 目标版本` 直接跳过；内容哈希已等于目标内容则视为已应用并推进 `base_rev`。 |
| 整目录提交：未受控文件按 `Add` 处理 | 与 `import` 语义一致，用户不必先 `add` / `rm`。代价是随手放进目录的临时文件也会进版本库，所以 CLI 提交前把新增清单打印出来。 |
| 两阶段提交做两次 out-of-date 校验 | `begin` 拦一次给出明确反馈，`finalize` 再拦一次堵住「会话期间别人抢先提交」。被拒会话转为 `aborted`，避免客户端拿同一个会话重试成功。 |
| GC 只回收 blob，不回收 tree 对象 | 设计 9.4 写的是「旧 tree 中残留的悬空哈希不删除」。一开始连 tree 一起回收，结果旧版本的整棵树展不平，`cat -r 1` 报的是「对象不存在」而不是 `CONTENT_PURGED`，连 `log` 的内容清单都取不到。留树、删内容才符合「元数据永久保留」。 |
| 可达性用反向引用表，不用遍历剪枝 | 一次遍历全部 `DISTINCT root_tree` 建出「对象 → 引用路径表」，`EstimatePurge` 与 GC 共用同一张表。剪枝遍历与预估算两套代码必然对不齐，实测预估与实际释放量一致（40 B / 40 B）靠的就是同源。 |
| GC 竞态防护不靠时间窗 | `objects` 表的行只由 `finalize_commit` 在写版本的同一事务里插入，所以「表里有行」等价于「某个已提交版本引用它」。早先按 `created_at >= mark_started` 兜底是错的：秒级精度会把同一秒内提交的正常内容永久保护起来，GC 一字节都收不回。 |
| `purge` 三件套不可拆 | 删除提交（移出 HEAD）+ `purged_paths` 标记（GC 跳过该路径）+ GC 任务。只删路径不写标记，旧版本仍引用内容，磁盘一字节不少；只写标记不删 HEAD，用户看到的目录还在。 |
| 内容被裁掉返回 `CONTENT_PURGED` | 这是容量策略的**预期状态**，不是数据损坏。客户端据此提示「该内容已按容量策略清理」，而不是让用户以为仓库坏了。 |

### M3 实施中新增的决策（2026-11-10，用户体系闭环阶段）

| 决策 | 结论与理由 |
| --- | --- |
| 新增错误码 `INVALID_ARGUMENT = 36` | 「scope 不在白名单」「过期时间早于现在」都是入参问题。复用 `INVALID_SESSION` 会让客户端误判成登录态失效并跳去重新登录，把用户带进死循环。 |
| 注册与账号在同一事务里创建 | `users(status='pending')` + `registration_requests(pending)` 必须一起出现，否则会出现「有申请无账号」或「有账号无申请」，审批时无从下手。 |
| 用户名冲突分三种提示 | 已被本地账号占用 / 属于 LDAP 账号 / 已有待审批申请。笼统的「已存在」会让用户反复重试或以为系统坏了。 |
| 审批通过时也递增 `token_version` | 与禁用账号同一机制：即便此前有人拿到过该账号的任何凭证，审批动作本身就把它们全部作废。 |
| `PasswordPolicyError` 实现 `Display` | 服务端要把「缺哪几类字符」一次性告诉用户，否则用户会一次改一条、来回试四遍。这条文案也是 Electron 端实时提示的同一份来源。 |
| 仓库申请审批复用一个 `insert_new_repo` | 直通建库与审批建库必须产出完全一致的仓库（repos 行 + owner 成员行 + r0 空版本），两处各写一遍必然漂移。 |
| SHARED_CAS 下「先建目录再提交事务」退化为空操作 | 设计 8.8 的初始化顺序假设了每仓库独立目录。统一共享 CAS 后不存在该目录，不变量简化为「事务提交成功即代表仓库可用」，不会出现「有 repos 行却不可用」的中间态。 |
| 申请审批后 r0 的作者是申请人而非审批人 | 仓库的主人是申请人；`log` 的第一条如果写着管理员，事后完全无法解释归属。 |
| PAT 的 scopes 独立于成员角色 | 角色决定「在仓库里能做什么」，scope 决定「这个令牌能做什么」。CI 只读令牌即便持有人是 owner 也不能提交、不能清理空间——这正是最小权限的落点。 |
| PAT 默认 scope 为 `read`，且不能签发超出本人权限的 scope | 不指定就按最小权限；普通用户创建 `admin` scope 直接拒绝，否则提权只需一步。 |
| `authenticate` 一个入口同时吃 JWT 与 PAT | 客户端手上只有一个「token」，不该让调用方先判断类型；靠 `vcs_pat_` 前缀分流，不试错解析。 |
| 申请列表按身份收窄 | 管理员看全部，普通用户只看自己的。审批状态本身也是信息，不该在用户之间泄露。 |
| 惰性过期而不是定时任务 | 没有后台调度器，所有读写申请入口先跑一次「把到期的置为 EXPIRED」。代价是一次多余的 UPDATE，收益是不会出现「列表 PENDING、审批说已过期」的割裂。 |

### M3 第二阶段：gRPC 服务层的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| 网络层单独成 `vcs-grpc` crate，不塞进 `vcs-server` | 两者都保持为纯 lib：`vcs-server` 是业务库，`vcs-grpc` 是网络层。若塞在一起，业务库会拖上 tonic/tokio 全套依赖，而且 bin 与 lib 会互相反向依赖（同一 package 里 bin 无法依赖自己新加的 service 库）。后来合并单二进制时由 `vcs-cli` 同时链接二者：`vcs serve` 提供常驻入口，存储运维改为 `vcs server info`，依赖方向依然单向。 |
| 业务错误放响应体，只有认证失败与未实现走 gRPC 状态码 | proto 每个响应都带 `Status`，客户端按 `ErrorCode` 分支即可。把 `QUOTA_EXCEEDED` 塞进 `tonic::Status` 会让客户端只能解析错误串，且丢了随状态返回的 `candidates`。 |
| **错误码必须显式 match，不能 `code as i32`** | Rust 侧 `ErrorCode` 没有显式判别值、`Ok` 是 0，而 proto 的 0 是 `UNSPECIFIED`、`OK` 是 1。直接 `as i32` 会让 36 个错误码整体错一位——客户端把「配额超限」当「入参非法」。改成穷尽 match 后新增变体会编译失败，强制回来对齐。 |
| `Arc<Mutex<ServerStore>>` 串行化，不用连接池 | `rusqlite::Connection` 是 `Send` 不是 `Sync`，而 tonic handler 要 `&self` 跨线程。SQLite 本来就单写入者，单机形态用一把锁最简单；换连接池 + `spawn_blocking` 是 M4 之后的并发优化。 |
| `MutexGuard` 绝不跨 `await` | 流式接口（`FetchObjects`）先把请求里的哈希收齐再一次性加锁读内容，避免 `!Send` 的 guard 被带过 await 点。 |
| `match self.api.store().xxx()` 是自死锁陷阱 | 探针表达式里的临时 guard 会活到整个 match 结束，arm 里再锁一次就是不可重入锁自锁。写完 `add_member` 后网络测试直接挂住，改为「先收进变量再 match」。 |
| `GetTree` 目前返回扁平全量 | proto 的 `Depth` 语义（立即子项 / 稀疏）需要客户端配合，M4 检出向导才真正用得上；现阶段把完整相对路径放进 `name` 字段，配合 `Checkout` 的对象流已够用，遇到非 `INFINITY` 直接返回 `INVALID_ARGUMENT` 而不是假装支持。 |
| `Change` 的条目类型借 `props` 承载 | proto 的 `Change` 没有 entry_kind 字段（M0 定稿时只有普通文件）。符号链接必须原样带过去，否则提交后退化成普通文件；约定 `props == b"symlink"`，加字段属于破坏契约的改动，留到确有需要时再做。 |
| 未实现的方法一律 `UNIMPLEMENTED` | 当时 `Lock`/`Unlock`、`RefreshToken`、`Logout`、LDAP 三项、`SetUserStatus`/`SetUserRole`、`SetRepoStatus`、`RemoveMember`/`SetMemberRole`、`SetRepoQuota` 都明确报错；后续逐步补齐——**LDAP 三项已实现**，成员/配额/仓库状态方法也已落地（见 §21）。宁可客户端收到「未实现」，也不能悄悄返回成功——那会让 GUI 以为操作生效了。 |
| `GetHead` / `GetRepo` 也走成员门 | 非成员连 head 与仓库名都不该知道。设计 8.9 的「ListRepos 不列出非成员仓库」是同一口径。 |

### M3 第三阶段：成员 / 配额 / 仓库状态的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| 成员变更立刻作废在途提交会话 | 设计 8.9 只要求「移除成员时同步把未完成会话置 aborted」。实现上把「降级到只读」与「禁用整个仓库」也纳进来：靠 `FinalizeCommit` 的二次校验虽然能拦住结果，但用户是在上传完才失败，白等一场。 |
| 不能移除自己 | owner 本来就受保护；maintainer 移除自己会把自己锁在外面（`repo_members` 已无该行，再想加回来需要 owner）。直接拒绝，让人去找 owner。 |
| `owner` 不可降级、也不可授予 | `RepoMemberRole::can_assign` 里 `Owner => !target.is_protected()` 已经表达「不能造 owner」，`set_member_role` 复用同一判定，不另写一套规则。 |
| `SetRepoQuota(inherit=true)` 与「显式给 0」是两件事 | 前者清零恢复继承全局（`QuotaSource` 会回到 `GLOBAL_DEFAULT` / `FALLBACK`），后者在 `inherit=false` 时表示「不设覆盖」，同样写 0 但语义靠调用方意图区分。审计里同时记录 from / to / inherit 三个值。 |
| 禁用仓库要连整个仓库的在途会话一起中止 | 只作废调用者自己的会话没有意义——仓库已经不可写，谁的会话都注定失败。`repo.status.set` 的审计里记下 `aborted_sessions` 数量。 |
| `GetHead` 从 `find_repo` 换成 `require_repo` | 之前只查成员资格，禁用的仓库仍能返回 head；网络测试里「禁用后 GetHead 应报 `REPO_DISABLED`」直接抓到了。现在状态与成员门都由 `require_repo` 统一把关。 |
| `GetRepo` / `GetRepoQuota` 对禁用仓库仍然可读 | 与 `GetHead` 相反：仓库设置页需要看到「已禁用」并提供启用入口，管理动作不能被自己的状态挡住。口径差异写在这里，避免后来者以为是漏改。 |

### M4 第一步：客户端技术选型的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| **传输层用 `@grpc/grpc-js`，本地语义留给 napi-rs** | 不是二选一。proto 是稳定契约（错误码编号被契约测试钉死），用 JS 客户端成本低，且流式接口（Checkout / PushObjects）在 grpc-js 里是一等公民；而版本语义（blake3、树编码、wc.db、冲突合并）是一致性风险最高的部分，必须复用 `vcs-core`，那只能走 napi。**若只能选一个，选 napi**：语义重复的代价远高于传输层重写。 |
| 不在 napi 里包 gRPC 客户端 | 那会把 tonic + tokio 拖进 Electron 主进程：预编译产物变大、崩溃半径变大、加载变慢，而它只负责转发 RPC。传输层的复杂度用 JS 承担更划算。 |
| M4 第一步的本地工作副本是 **JS 最小实现** | 单人提交闭环需要先在真实网络与文件系统上跑通；把 `vcs-core` 编进主进程是独立的一步工程（三平台预编译、加载路径、签名）。所以先用 `manifest.json` + `baseline/` 做到「检出 / 状态 / 离线 diff / 提交后刷新基线」，接口按 `WorkingCopy` 的语义设计，**下一步换成 napi 实现时调用方不用改**。代价明确写在文件头：没有冲突合并、没有稀疏检出、没有纳秒 mtime 快路径。 |
| 主进程是唯一发起网络与文件操作的地方 | 渲染进程 `sandbox: true` + `contextIsolation: true` + CSP `script-src 'self'`，即使页面被注入脚本也拿不到 token 与磁盘。所有 IPC 返回统一 `Envelope<T>`，业务错误带 proto 的 `ErrorCode`，界面按码决定「提示」还是「让我重新登录」。 |
| 客户端也做一次 out-of-date 检查 | 服务端会拦，但客户端先拦能给出可操作的提示（「请先更新再提交」）。这是 UX，不是安全边界——服务端严格校验一次都没省。 |
| 提交前重读内容并校验哈希 | 扫描与推送之间用户可能又改了文件。`localChanges` 给出哈希后，提交前再读一次并比对，不一致直接拒绝重来，避免提交出「内容与地址不符」的对象。 |
| 端到端冒烟而不是只 typecheck | `npm run typecheck` 只能证明类型对；gRPC 流式调用、proto-loader 的字段映射、路径处理只能真跑。冒烟脚本起真实 `vcs serve`、真实建库检出提交，并校验服务端对象内容与本地一致。 |

### M4 第二步：napi 工作副本与更新闭环的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| 工作副本换成 napi 复用 `vcs-core::wc`，删掉 JS 实现 | 上一轮的 JS 最小实现是脚手架，不是终点：`wc` 有 22 个单测盯着纳秒 mtime 快路径、冲突三哈希、COW 更新，在 JS 里复制必然走样。现在 `desktop/src/main/wc.ts` 只剩类型化包装，一行语义都没有。 |
| 不引 `@napi-rs/cli`，直接 `cargo build` + 改后缀 | 我们只需要「产出一个 Node 能 `require` 的动态库」。cdylib 改名 `.node` 即可加载，少一条构建工具链，CI 也少一步。`scripts/build-native.cjs` 负责按平台选 `dylib`/`so`/`dll`。 |
| 内容用 `MemoryObjectStore` 喂进 `vcs-core` | 桌面端没有本地 CAS，而检出 / 更新 / 提交收尾都需要 `&dyn ObjectStore`。把刚拿到的 Buffer 塞进内存存储，直接复用同一套 pristine 写入逻辑，不必为桌面端造第二个存储实现。 |
| napi 只做类型转换，不做业务判断 | 所有判定（哈希校验、冲突分类、删除幂等）都在 Rust。这样「桌面端和 CLI 行为不一致」这类 bug 没有产生的土壤。 |
| `wcInfo` 同时返回 `oldestRev` | 混合版本：head 已推进，但刚 revert 过的条目仍停在旧基线。`update` 必须从最旧版本取差异——这个坑在 CLI 阶段踩过一次（M2），桌面端复用了同一个解。 |
| 冲突在客户端也拦一次 | 与 CLI 的 `vcs commit` 一致：带冲突一律拒绝，列出冲突路径，让用户还原或手工合并。服务端也会拦，这里只是更早、更具体。 |
| 冒烟用 CLI 扮演「另一个人」 | 更新与冲突需要服务端前进。与其在测试里伪造 RPC，不如真用 `vcs import` 从另一个目录提交——这也顺带验证了「CLI 与桌面端写的是同一个仓库、同一套语义」。 |

### M4 第三步：注册与审批台的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| 免认证接口用「临时连接」而不是全局 client | 注册发生在登录之前。给它们单独开一个 `VcsClient`（用完即关），避免把「未登录」状态混进已登录会话，也不会污染当前 token。 |
| 拒绝必须填原因（界面与后端双约束） | 后端已经强制（`INVALID_ARGUMENT`）；界面上把原因输入框放在每次操作旁边，而不是弹一个全局对话框——审批是逐条进行的，全局输入框很容易填错行。 |
| 角色只影响入口显隐，权限判定仍在服务端 | 管理员看到「直通新建」与审批台，普通用户看到「提交建库申请」。这只决定"看不看得见"，每个 RPC 都会独立校验角色与成员资格。 |
| 审批建库默认不核定配额（继承全局） | 审批时强行让管理员填一个数字，结果多半是随手填。留空即继承全局默认，需要限额时再到仓库设置里调——这也是设计 9.6 的优先级顺序。 |
| 冒烟覆盖「非管理员自开通」 | 注册/审批/建库是给"别人"用的能力，只有管理员自己跑通不算数。冒烟里真的注册 bob、审批、设密码、用 bob 登录、申请建库、审批、用 bob 读 head。 |

### M4 第四步：成员管理页的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| owner 那一行不给操作按钮 | 服务端会拒（`REPO_OWNER_PROTECTED`），但让用户点了才被告知是浪费。界面上直接显示 `owner` 标签、无下拉无移除，把规则摆在明处。 |
| 角色下拉只列 maintainer / writer / reader | 把别人提成 owner 服务端也不允许（owner 唯一），列出来只会诱导误操作。 |
| 搜索结果里「已是成员」的置灰 | 添加成员最常见的误操作是重复添加（服务端返回 `REPO_MEMBER_EXISTS`）。在候选列表里直接标出来，比报错更省一次往返。 |
| 改角色 / 移除后立刻刷新成员列表 | 这两个动作会顺带作废对方的在途提交会话，界面上要能立刻看到结果，而不是等下次切仓库。 |
| 搜索只返回 ACTIVE 用户的三项字段 | 服务端已如此（`SearchUsers`），界面上也不显示角色与状态：加人只需要认人。 |
| 冒烟用「owner 加管理员进来再移除」验证权限收回 | 管理员被移除后也会立刻失去访问权，这是「管理通道 ≠ 成员资格」的最直接证明。 |

### M4 第五步：空间治理面板的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| 候选目录同时显示「可释放」与「当前」两个数 | 两者口径不同：`unique_bytes` 是「只被该目录独占的对象字节（跨全部历史版本）」，可能**大于** `logical_bytes`（HEAD 里这些文件的字节）。只显示一个数字必然让人困惑，面板里直接写清口径。 |
| 清理必须先「预估所选」再「清理所选」，并在确认框里写清后果 | 清理会生成删除提交并物理删除内容，不可撤销。dry-run 是设计 9.3 的核心体验（"预计释放 12.4 GB，影响 3 个版本"），界面不能跳过。 |
| 「立即释放」默认勾选 | 会走到这个面板的人，基本就是空间不够；默认 7 天宽限期等于没解决问题。未勾选时提示「需要立刻腾空间请勾选」。 |
| 清理后立刻查 GC 状态并展示实际释放量 | 预估与实际的对比是这套机制的可信度来源。M2 的实现里两者同源（同一张反向引用表），界面上把结果直接摆出来，用户才能相信"预估不是拍脑袋"。 |
| 侧栏限高 + 滚动 | 仓库 / 成员 / 空间三块叠在一列，窗口不高时会溢出。`max-height: calc(100vh - 110px)` + 内部滚动，比让整页滚动更可控。 |

### M4 第六步：打包与首次运行体验的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| 连接信息明文、凭证加密，两者分开存 | `settings.json` 里只放服务端地址与上次的用户名；token 用 `safeStorage`（钥匙串 / DPAPI / libsecret）加密后再落盘。**加密不可用时宁可不存**，也不写明文——重启多登一次是小事，凭证泄露是大事。 |
| 渲染进程永远拿不到 token | 只有主进程持有凭证；渲染进程通过 `loadPrefs` 得到「地址 + 用户名 + 有没有记住」，通过 `tryResume` 得到「恢复了 / 没恢复」。少一个泄露面。 |
| 恢复失败静默处理 | token 过期、被撤销、换机器（钥匙串重置）都会走到这里，这不是用户做错了什么。清掉凭证、把登录框留在眼前即可，不弹错误框。 |
| 主动「断开连接」会清除凭证 | 用户点断开的意思是「别再记住我」。服务端地址与用户名保留，方便下次登录。 |
| `.node` 必须从磁盘加载，asar 里不行 | electron-builder 配了 `asarUnpack: native/**/*.node`，`wc.ts` 里把 `app.asar` 改写为 `app.asar.unpacked`。这一条在开发态无法覆盖，只能靠打包后实测。 |
| proto 在打包前复制进 `desktop/proto/` | monorepo 的真源在仓库根，而 electron-builder 只打包应用目录。与其在运行时猜相对路径，不如构建时复制一份（`scripts/stage-assets.cjs`），客户端按两个候选路径探测。 |
| 不做代码签名与公证 | 现阶段产物用于内部试用。正式发布需要开发者证书、macOS notarize 与 Windows 代码签名，凭证不该进仓库；配置里显式 `identity: null`，避免有人误以为已签名。 |
| asar 默认开启，但提供 `pack:unpacked` | asar 能减少文件数与启动索引开销；但受限环境可能拒绝写 asar 流（本次验证的沙箱就是），因此保留 `--config.asar=false` 的等价脚本。两种布局下路径改写都已覆盖。 |

### M4 第七步：冲突三栏与基线收敛的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| 冲突发生时把服务端内容也缓存进 pristine | 三栏合并必须能**离线**读到 theirs。原先只有 base 进了 pristine，theirs 只在服务端；每次合并都要联网重取一遍，且断网就没法处理冲突。缓存成本是一份内容（CAS 去重后通常为 0）。 |
| 提供 mine / theirs / custom / delete 四种选择，不做自动合并 | 三方自动合并要在没有语法理解的前提下猜语义，猜错比重来一次代价大得多。用户明确点一个按钮，语义就明确了。 |
| 默认编辑框填「我的内容」 | 大多数冲突的正确结果是「以我为主、补上对方的改动」。预填 mine 让最常见的路径只需改几行，而不是从空白开始。 |
| 二进制文件禁止文本合并 | 出现 NUL 就按二进制处理：三栏显示「（二进制内容，无法文本合并）」，编辑框与「保存合并结果」禁用，只留「保留我的 / 采用服务端 / 删除」。给二进制一个编辑框只会产生损坏的文件。 |
| 解决后不刷新 mtime/size | 只清冲突、把状态改回 `normal`。下一次扫描会发现内容与基线不同 → 正确显示为待提交的 `MODIFY`。若顺手把 mtime 一起更新，`status` 的快路径会认为「没变过」，用户会以为合并丢了。 |
| 新增 `advance_normal_bases`（全量更新后推进基线版本） | 早先 `oldest_rev` 会被「在仓库里从未被改过」的条目一直钉在旧版本上，导致每次 update 都重算同一段差异、重复下载对象。全量 update 后把干净条目推进到 head，`oldest_rev` 才收敛。冲突条目跳过——它们的内容是本地版本，推进等于谎报「已是最新」。 |
| 该推进放在 core 而不是自动发生 | `apply_update` 是通用接口，理论上可以只传部分路径（单文件更新）。「变更集覆盖整个仓库」是调用方的知识，所以由 `flow.updateWorkingCopy` 显式调用，并在 core 的方法注释里写清前提。 |

### M4 第八步：回收站与撤销清理的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| 撤销 = **新提交**，不是回滚历史 | revision 只增不改（设计 4.1）。撤销会再写一个把内容放回去的版本，"撤销"这个动作本身也留在历史里，事后能查清谁在什么时候恢复了什么。 |
| 撤销前必须检查对象是否还在 | GC 已把 blob 物理删掉的，**没有任何办法恢复**。此时返回 `CONTENT_PURGED` 并说清"有几个对象已被回收"，而不是造一个指向空内容的版本——后者会让用户以为数据回来了，直到检出才发现是空文件。 |
| 失败时不改标记状态 | 撤销失败（内容已回收）时 `purged_paths.state` 保持 `active`：记录还在，用户能看到"这条清理过、且内容已经没了"，而不是记录神秘消失。 |
| 内容从"最近一个仍包含该路径的版本"取 | 不重写历史、不改版本号，只是从旧树里读出 blob 哈希再引用一次。CAS 下这就是零拷贝。 |
| 重复撤销返回 `INVALID_ARGUMENT` | 幂等的"再撤销一次什么都不做"会让人怀疑到底生效没有。明确告诉用户"已经撤销过了"。 |
| UI 用两段式：状态标签 + 撤销按钮 | 三种状态（宽限期 / 已生效 / 已撤销）语义差别很大，尤其"宽限期"意味着还来得及。列表里直接标出来，比统一显示"已清理"有用。 |
| 客户端新建 `protoPath()` 探测顺序：开发态优先仓库根 | 打包会在 `desktop/proto/` 留一份副本；若让它优先，新增 RPC 后开发态会一直用旧契约，报"方法不存在"，排查成本极高（本轮实际踩到）。 |

### M4 第九步：保留策略的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| `path_pattern` 用真正的正则，引入 `regex` crate | 设计 9.7 写的就是 `^20\\d{4}$` 这种形式。自造匹配器（通配 / 前缀）看起来能省一个依赖，但用户迟早要写 `20(1[0-2]|0[1-9])`，那时再造一遍就是灾难。正则语法**在保存策略时**就校验，不留到执行时才报错。 |
| 三条限制是「并集」语义 | `keep_months` / `max_bytes` / `max_age_days` 各自是一条上限，**任何一条被违反**该目录就成为候选。这符合「保留策略 = 一组不该越过的界」的直觉，也避免"三个条件都满足才删"这种几乎不会触发的组合。 |
| 目录按名称倒序当作「从新到旧」 | 按月归档的命名（`202610`）天然可比。规则里没有引入日期解析——那会把"目录名叫什么"和"什么时候创建"绑死，反而不灵活。 |
| 策略默认 `dry_run`，删除必须显式开关 | 自动删数据的默认值只能是"不删"。CLI 需要 `--execute`、界面需要勾「允许自动删除」，服务端还会拒绝"全部策略都是 dry_run 却要求执行"的请求——三层都拦一次，代价很低。 |
| 配置权限收到 owner / maintainer | 手动 `purge` 只要 writer 就够（那是人当场确认的动作）；而策略会在无人值守时删数据，性质不同。用 `can_manage_members` 复用既有角色矩阵，不新造一套。 |
| 执行复用 `purge`，不另写一条删除路径 | 配额预检、路径裁剪、GC、审计、回收站记录全部自动继承。少一条路径就少一处不一致。 |
| 规则扫描只看 HEAD 的顶层目录 | 保留策略是"按月归档"场景的工具，先做对一件事。子目录粒度、按文件规则留给真正需要的人提需求——现在加上只会让语义变模糊。 |
| `purge_estimate` 从 `estimate_purge` 抽出 | 保留策略要预估可释放量，但它是内部调用、不该再走一遍成员与 scope 校验（外层已经校验过）。抽出纯计算部分，权限检查留在公开方法里。 |

### M4 第十步：配额设置页与后台维护的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| 配额设置做成弹窗而不是第四块面板 | 侧栏已经三块（仓库 / 成员 / 空间），再加一块就挤了。配额是「偶尔改一次」的设置，弹窗比常驻面板更合适，也避免了把「用量」和「上限」混在一起看。 |
| 弹窗里同时给「全局默认」与「本仓库」 | 设计 9.6 的核心是三层优先级（单仓库覆盖 → 全局默认 → 系统兜底）。只显示本仓库的数字，用户永远不知道为什么生效值是那个数；两个都摆在眼前，`来源` 那一行才有意义。 |
| `repos.grace_days` 用起来了 | schema 里一直有这个字段，但 `purge` 早先硬编码 7 天忽略了它。现在宽限期按仓库配置计算，并补了 `set_repo_grace_days`（写权限即可：这是 owner 自己的空间治理动作，不是全局策略）。 |
| 后台维护只做「转正 + GC」，不自动执行保留策略 | 保留策略要删数据，而 `purge` 的整条链路（`begin_commit` / `finalize_commit`）都要求 session 与成员资格。让系统身份绕过这套权限，等于在权限模型上开了个后门。要做就得正经引入「系统 actor」并逐步放开，那是独立一步——在那之前宁可少做，也不绕。 |
| 维护任务在 `spawn_blocking` 里跑 | `ServerStore` 全是阻塞的 SQLite / 文件操作。直接在 async 任务里调用会把整个 gRPC 运行时卡住一次大 GC 的时长。 |
| 定时器用 `MissedTickBehavior::Delay` | 上一轮超时不补跑：维护是幂等的，堆积反而伤磁盘。 |
| 维护任务 `repo_id` 留空 | 它是系统级任务，不属于任何仓库。代价是 `gc-status` 查不到它（那个接口按仓库维度鉴权），所以 CLI 里明确写「系统级任务，不归属任何仓库」。 |

### M4 第十一步：系统身份与保留策略自动执行的决策（2026-11-10）

| 决策 | 结论与理由 |
| --- | --- |
| 系统身份是 `Session` 上的一个 `kind`，不是「超级管理员」 | 定时任务确实需要一个「没有成员记录」的调用者。做法是给 `Session` 加 `ActorKind::System`，并且**只**跳过成员资格与成员角色这两道门；仓库状态、配额、out-of-date、变更集校验一律照旧。写成 `role = Admin` 的假会话会顺手绕过一堆管理员专属接口，那是另一个后门。 |
| 系统身份的构造**收口在 `Session::system()`** | `authenticate` 的两条路径（JWT / PAT）都显式构造 `ActorKind::User`，所以任何 token 都换不出系统身份。这一点有测试守着（`system_session_cannot_be_authenticated`）。 |
| 放行点逐个标注，而不是在入口统一 `if system { return Ok }` | 现在的做法是把「取成员角色」集中成一个表达式：`if session.is_system() { Owner } else { member_role(...)? }`，共 10 处。每一处都是显式的、可 grep 的；将来要审计「系统到底能做什么」，一次搜索就能列全。 |
| 自动执行只挑「启用且非 dry_run」的策略 | 手动执行时，全部策略都是 dry_run 会报错（提醒用户先关掉）；后台执行则**跳过** dry_run 的策略而不是报错——否则一个仓库里放了一条试运行的策略，就会让整轮维护失败。 |
| 自动执行走回收站宽限期（`immediate=false`） | 无人值守的删除更需要「能反悔」。`vcs maintenance` 之后 `purged` 里能看到这些记录，还能撤销。 |
| 单个仓库失败不中断整轮维护 | 定时任务最忌讳「一个坏仓库卡死全库」。失败只打日志（带错误码），继续下一个仓库。 |
| 维护顺序：保留策略 → 转正 → GC | 策略产生的删除记录可以在**同一轮**里转正（宽限期为 0 的仓库）并回收，用户不必等下一轮。 |

## 16. M0 验收记录（2026-11-10，配额层级与契约收口后复验）

本机环境：Rust 1.95、Node 22、系统未安装 protoc（本地校验由 `grpcio-tools` 提供 protoc，CI 使用 `arduino/setup-protoc`）。

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（零警告） |
| `cargo test --workspace` | 通过，`vcs-core` 4 个单测全绿 |
| `cargo run -p vcs-cli -- "docs/../proto/repo.proto"` | 输出 `proto/repo.proto`，路径规范化生效 |
| `protoc -I=proto --descriptor_set_out=... proto/repo.proto` | 通过，生成 descriptor 7.8 KB |
| `schema/server.sql` / `schema/wc.sql` 在 SQLite 内存库执行 | 通过，分别创建 14 / 7 个表与视图 |
| `desktop` 的 `npm run typecheck` | 通过 |

M0 workspace 保持零外部依赖，可离线 `cargo check`；`vcs-core` 已包含领域模型、`ObjectStore` / `PurgePlanner` 契约、容量治理类型、路径规范化与内存对象存储的测试和实现。tonic / sqlx / blake3 / zstd / napi-rs 均在 M1 引入，不在本阶段产生网络依赖。

## 17. M1 验收记录（2026-11-10）

### 17.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（零警告） |
| `cargo test --workspace` | **62 个测试全绿**：`vcs-core` 42 单测、`vcs-server` 14 集成、`vcs-proto` 4 契约、`vcs-cli` 2 单测 |
| `vcs-proto` 代码生成 | 通过，`protoc` 由 `protoc-bin-vendored` 提供，宿主机无需预装 |
| 生成规模 | 133 个消息、14 个枚举、3 个 service（server + client 双套） |
| `schema/server.sql` | 22 个表 / 视图；`schema/wc.sql` 7 个表 |
| `desktop` 的 `npm run typecheck` | 通过 |

### 17.2 端到端流程（真实执行，非模拟）

```
init-admin（bootstrap，仅空库一次） → login（Argon2id → HS256 JWT）
→ repo-create（管理员直通，写审计 + 登记 owner 成员行）
→ user-create / member-add / member-list（角色矩阵校验）
→ import（两遍扫描：预检 → 落盘 → 单事务分配 rN）
→ checkout（r1/r2 任意版本，同步写 pristine）
→ status（纳秒 mtime 快路径）→ diff（完全离线，LCS 行级 diff）
→ import 再次提交（自动识别 A/M/D）→ log → info
```

关键观测结果：

| 场景 | 观测 |
| --- | --- |
| 首次导入 4 个文件（含 200 KB 全 'A' 的 CSV） | `r1：新增 4`；对象池 **500 字节 / 9 个对象**，与 `find + stat` 逐字节一致（zstd 把 200 KB 压到 200 字节以内） |
| 等长改写 `收入 100` → `收入 120` 后立刻 `status` | 正确报 `M`（修复前会漏报为「干净」） |
| 离线 `diff` | 输出标准 unified 格式，`@@ -1,2 +1,2 @@` 行号正确 |
| 重复 `import` 无改动 | `没有变更：r2 之后工作内容一致，未生成新版本` |
| 非成员读取仓库 | `RepoNotMember: 不是该仓库成员，无权访问` |
| reader 提交 | `RepoMemberForbidden: 当前成员角色为只读，不能提交` |
| 1 KiB 上限仓库导入 50 KB 随机文件 | `QuotaExceeded`，且**对象池前后均为 13 字节**（只有建库时的空树），无孤儿对象 |
| 单仓库 8 MiB 覆盖全局 1 KiB 默认 | 导入成功，`生效配额` 显示「来源：单仓库覆盖」 |
| 检出历史版本 `-r 1` | 得到旧内容；`cat -r 1` 同样正确 |
| 未登录调用 | `尚未登录，请先执行：vcs login --username <用户名>` |

### 17.3 M1 未覆盖（明确留给后续）

- 尚无网络服务：`ServerStore` 未挂 gRPC，Electron 端 IPC 仍是 `notWired` 占位；
- `commit` 仍是「整目录全量提交」，没有 `BeginCommit` 会话、断点续传与单文件级提交；
- 无 `update` / `revert` / 冲突三栏；
- 无 GC：被删除路径的对象仍在盘上，`reclaimable_hint` 只是乐观估计；
- 无 LDAP、无自助注册审批、无 PAT、无 ACL / 锁；
- 无 FastCDC 分块：整个文件作为一个 blob，大文件改动会整份重传。

## 18. M2 验收记录（2026-11-10）

### 18.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（零警告） |
| `cargo test --workspace` | **93 个测试全绿**：`vcs-core` 59 单测、`vcs-server` 28 集成、`vcs-proto` 4 契约、`vcs-cli` 2 单测 |
| `schema/server.sql` / `schema/wc.sql` | 未改动（M1 定稿的 22 / 7 个表视图继续够用） |
| `desktop` 的 `npm run typecheck` | 通过 |

### 18.2 端到端流程（真实执行，非模拟）

```
import（r1 三个文件）
→ checkout wc1 / wc2（同版本两份工作副本）
→ wc1 改一个、加一个、删一个 → status（M/A/D 三项）
→ commit wc1（BeginCommit → 分批 PushObjects → FinalizeCommit → mark_committed）→ r2，status 干净
→ update wc2（GetChanges r1→r2 → apply_update）→ 更新 1 / 新增 1 / 删除 1，status 干净
→ wc1 与 wc2 同时改同一文件，wc1 先 commit（r3）
→ wc2 直接 commit → OutOfDate 拒绝
→ wc2 update → 内容冲突 1 处，本地内容保留，status 显示 C
→ wc2 带冲突 commit → 被拦截
→ wc2 revert → 回基线、冲突清除 → 再 update → 补齐服务端版本（oldest_rev 生效）
```

清理闭环：

```
candidates → 202610 / 202611 各自的逻辑大小与独占大小
→ estimate 202610 → dry-run：可释放 40 B，不会释放 46 B（被 202611 共享），影响 1 个版本
→ purge 202610 --immediate → 删除提交 r2 + 路径裁剪 + GC 清扫 1 个对象，实际释放 40 B
→ cat -r 1 202610/oct.txt → ContentPurged（内容已按容量策略清理）
→ purge 202611（不带 --immediate）→ 进入回收站，gc 清扫 0 字节
```

关键观测：

| 场景 | 观测 |
| --- | --- |
| 预估 vs 实际释放量 | 预估 `reclaimable_bytes` 40 B，GC `reclaimed_bytes` 40 B，**逐字节一致**（同一张反向引用表推算） |
| 共享对象 | 两个月份共享的模板压缩后 46 B，被计入 `shared_bytes`，清理后文件仍在、`cat` 可读 |
| 跨仓库共享 | 另一个仓库引用同一份内容，清理 + 全库 GC 后该内容仍可读（只按路径裁剪，不按仓库裁剪） |
| 旧版本读取 | `ContentPurged`，而不是 `ObjectMissing` |
| 宽限期 | 未加 `--immediate` 时 `gc` 清扫 0 字节，内容保留；PENDING 不会提前转 ACTIVE |
| COW 生效 | 改 202611 后 202610 的文件哈希不变（单测断言） |
| 混合版本 | 更新单个条目后，未触及的条目仍保留旧 `base_rev`；`oldest_rev` 保证下次 update 不遗漏 |

### 18.3 M2 未覆盖（明确留给后续）

- 仍是本地直连形态：`ServerStore` 未挂 gRPC，Electron 端 IPC 仍为占位；
- GC 是同步执行、全量遍历：没有后台 worker、没有分批增量标记，`gc_jobs` 的 `queued/marking/sweeping` 状态仅为 M3 的异步化预留；
- `purged_paths` 只做字面前缀匹配，不支持通配 / 正则（留给 `retention_policies`）；
- 没有「撤销清理（revert purge）」与回收站列举接口，宽限期只能等；
- rename / copy 变更 `apply_update` 直接报错，不做自动应用（需要用户显式确认）；
- 无 FastCDC 分块、无 ACL / 锁、无 LDAP / 自助注册 / PAT。

## 19. M3 第一阶段验收记录（2026-11-10，用户体系闭环）

### 19.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（零警告） |
| `cargo test --workspace` | **101 个测试全绿**：`vcs-core` 59 单测、`vcs-server` 36 集成、`vcs-proto` 4 契约、`vcs-cli` 2 单测 |
| 错误码契约 | 1–36 全部钉死（新增 36 = `INVALID_ARGUMENT`），编号只增不改 |
| `schema/server.sql` / `schema/wc.sql` | 未改动（`registration_requests` / `repo_creation_requests` / `pat_tokens` 早在 M0 就位） |
| `desktop` 的 `npm run typecheck` | 通过 |

### 19.2 端到端流程（真实执行，非模拟）

```
register（免登录，只收用户名/姓名/理由）
→ login → AccountPending（不能登录）
→ 注册时弱密码被拒（列出缺哪几类字符）→ 合规密码成功
→ register-approve（管理员，审批后即可登录）
→ login → 成功（角色 writer）
→ repo-request（申请建库，不填容量）→ import → RepoNotFound（申请未审批时不可用）
→ repo-approve（管理员只点通过）→ 仓库创建（固定 10 GiB）+ 申请人自动成为 owner + r0
→ repo-expand（owner 申请扩容，固定 +10 GiB）→ repo-expand-approve（管理员按磁盘余量批准）→ 上限 20 GiB
→ info → admin 尝试读取该仓库 → RepoNotMember（admin 也需被 owner 加为成员）
→ 申请人 import → r1
→ pat-create --scopes read → login --pat（读 OK）
→ import → PermissionDenied（令牌没有 write 权限，尽管持有人是 owner）
→ pat-revoke → login --pat → PatRevoked
```

### 19.3 关键观测

| 场景 | 观测 |
| --- | --- |
| 未审批登录 | `AccountPending: 账号待审批，尚不能登录` |
| 已注册未审批就登录 | `AccountPending`，提示「账号待审批」，不是「密码错误」 |
| 弱密码 | `PasswordPolicyViolation`，一次列出「长度不足；缺少数字；缺少大写字母；缺少特殊字符」 |
| 普通用户审批 | `PermissionDenied: 仅管理员可审批仓库申请` |
| 未审批仓库 | `RepoNotFound`，`repo_creation_requests` 里只有单据，没有 `repo_id` |
| 审批后归属 | owner 成员行 + r0 空版本 + r0 作者为申请人 |
| admin 使用他人仓库 | `RepoNotMember`（管理通道不等于成员资格） |
| 只读 PAT 提交 | `PermissionDenied: 当前访问令牌没有 write 权限，不能提交` |
| 撤销后 | `PatRevoked`，且列表里明文永不出现 |

### 19.4 本阶段未覆盖

- **LDAP 登录与组角色映射**：当时列为「需要 mock 目录，单独一轮」；2026-11-12 已接入，见 §33（真机 mock 目录集成测试仍待补）；
- **gRPC 服务层**：`ServerStore` 仍未挂 tonic，Electron 的 IPC 还是占位；审批台目前只有 CLI 形态；
- **ACL（路径级权限）与锁**；
- 注册防刷（IP / 用户名限流、验证码）；
- refresh token 轮换：目前 JWT 短时有效，过期需重新登录；
- 成员被移除时批量把未完成 `upload_sessions` 置为 `aborted`（`FinalizeCommit` 的二次校验已能兜住结果，但存量会话不会主动清理）。

## 20. M3 第二阶段验收记录（2026-11-10，gRPC 服务层）

### 20.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（零警告） |
| `cargo test --workspace` | **109 个测试全绿**：`vcs-core` 59、`vcs-server` 36、`vcs-proto` 4、`vcs-grpc` 4 单测 + 4 端到端、`vcs-cli` 2 |
| 端到端形态 | 测试里**真的起服务、真的走 TCP**（内核分配端口 + `serve_with_incoming_shutdown`），不是 mock |
| `desktop` 的 `npm run typecheck` | 通过 |

### 20.2 覆盖的 RPC

| service | 已实现 |
| --- | --- |
| `AuthService` | Login、Register、GetRegistration、ListRegistrations、ApproveRegistration、RejectRegistration、WhoAmI、CreatePat、ListPats、RevokePat |
| `RepoService` | GetHead、GetRevision、GetTree、GetLog、Checkout（服务端流）、Update、FetchObjects（双向流）、BeginCommit、PushObjects（客户端流）、FinalizeCommit、AbortCommit、GetQuota、ListPurgeCandidates、EstimatePurge、Purge、GetGcStatus |
| `RepoAdminService` | RequestRepo、GetRepoCreation、ListRepoCreations、ApproveRepoCreation、RejectRepoCreation、CreateRepoDirect、ListRepos、GetRepo、ListMembers、AddMember、SearchUsers、GetQuotaDefaults、UpdateQuotaDefaults、GetRepoQuota |

明确返回 `UNIMPLEMENTED` 的（当时清单，LDAP 三项的后续补齐见 §33）：Lock/Unlock、RefreshToken、Logout、GetLdapConfig/UpdateLdapConfig/TestLdapConnection、SetUserStatus/SetUserRole。

（`SetRepoStatus` / `RemoveMember` / `SetMemberRole` / `SetRepoQuota` 已在 M3 第三阶段补齐，见 §21。）

### 20.3 端到端实测

| 场景 | 观测 |
| --- | --- |
| 无凭证调用 `GetHead` | 传输层 `UNAUTHENTICATED`（客户端据此跳登录页，而不是弹业务错误） |
| 密码错 | 200 + `INVALID_CREDENTIALS`（编号 12，验证错误码没错位） |
| 完整提交链 | `BeginCommit` 返回 `missing_hashes=[blob]` → 客户端流推对象 → `PushAck{1 个对象}` → `FinalizeCommit` 返回 `rev=1` 与 `root_tree` |
| `GetTree` | 返回 `202610/summary.txt`，与 `Checkout` 流里的对象内容一致 |
| `GetLog` | r0 + r1 两条，r1 的 message 与提交时一致 |
| `GetQuota` | `used_bytes > 0`，`effective.source = REPO_OVERRIDE` |
| 过期提交 | `base_rev=99` → `OUT_OF_DATE`（编号 2） |
| 非成员读仓库 | `REPO_NOT_MEMBER`（编号 28），加成员后同一请求变 `OK` |
| `ListRepos` | 只返回自己参与的仓库（bob 加成员后能看到 1 个） |
| 注册→审批→登录 | 全走网络接口；注册时弱密码被拒、未审批不可登录、审批后同一密码可登录 |
| 30 天免登录 | 全走网络接口：桌面端固定 `remember_me=true` 签发 30 天，CLI / Web 管理端 `false` 仍是 12 小时，长期 token 的 `WhoAmI` 可用 |
| 未实现方法 | `Lock` 返回 `UNIMPLEMENTED`，不会假装成功 |
| 清理预估 | 空仓库 `EstimatePurge` 正常返回 0 字节，而非报错 |

### 20.4 本阶段未覆盖

- **Electron 仍未接线**：IPC 还是 `notWired` 占位，M4 才把 GUI 接到这层（这是下一个里程碑的主要工作）；
- 内置 TLS / 鉴权网关：当前只绑 `127.0.0.1`，对外部署需前置反向代理；
- 连接池与 `spawn_blocking`：所有 RPC 共享一把锁，长事务（大提交）会阻塞其他请求；
- 服务端流没有背压控制：`Checkout` 一次性把对象读进内存再分包，仓库很大时会吃内存（M4 改成分批惰性读取）；
- 上面列出的 `UNIMPLEMENTED` 方法（成员与仓库治理四项已在 §21 补齐）；
- CLI 仍是本地直连，暂无 `--remote` 模式（改造成本低，等 Electron 定稿后一起做，避免两套客户端代码）。

## 21. M3 第三阶段验收记录（2026-11-10，成员 / 配额 / 仓库状态治理）

这一阶段补齐的是「GUI 做成员管理与仓库设置页所需的最小 API 集」——没有它们，M4 的界面只能读不能改。

### 21.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（零警告） |
| `cargo test --workspace` | **114 个测试全绿**：`vcs-core` 59、`vcs-server` 40、`vcs-proto` 4、`vcs-grpc` 4 单测 + 5 端到端、`vcs-cli` 2 |
| `desktop` 的 `npm run typecheck` | 通过 |

### 21.2 新增能力

| 层 | 内容 |
| --- | --- |
| `ServerStore` | `remove_member`、`set_member_role`、`set_repo_quota`、`set_repo_status`、`head_info`、`username_by_id`、`abort_sessions_of` |
| gRPC | `RemoveMember`、`SetMemberRole`、`SetRepoQuota`、`SetRepoStatus`（当时 `UNIMPLEMENTED` 剩 Lock/Unlock、RefreshToken、Logout、LDAP 三项、SetUserStatus/SetUserRole；**LDAP 三项已于 2026-11-12 补齐，见 §33**） |
| CLI | `repo-list`、`member-remove`、`member-set-role`、`repo-quota`、`repo-status` |

### 21.3 关键观测

| 场景 | 观测 |
| --- | --- |
| owner 移除 writer | 成员行删除；对方手上的 `BeginCommit` 会话立刻变 `aborted`，`FinalizeCommit` 报 `INVALID_SESSION` |
| 移除 / 降级 owner | `REPO_OWNER_PROTECTED` |
| maintainer 移除 reader | 成功；maintainer 移除自己 → `REPO_MEMBER_FORBIDDEN` |
| writer 降为 reader | 会话作废，之后 `BeginCommit` 报 `REPO_MEMBER_FORBIDDEN` |
| maintainer 把人提成 maintainer | `REPO_MEMBER_FORBIDDEN` |
| 设置 1 MiB 上限 | `QuotaSource::RepoOverride`；`--inherit` 后回到 `FALLBACK` |
| 非管理员改配额 | `PERMISSION_DENIED` |
| 禁用仓库 | 在途会话作废；`GetHead` / `BeginCommit` / `FilesAt` 全部 `REPO_DISABLED`；恢复 active 后立即可用 |
| 网络层一致性 | 同样的四条链路在 gRPC 端到端测试里跑过一遍（加成员 → 改角色 → 移除 → 被移除者失去访问权；配额设置 → 回读；禁用 → 拒绝 → 启用） |

### 21.4 剩余（M3 收尾项）

- ✅ **LDAP 登录与组角色映射**：2026-11-12 已接入（并同时实现首位用户引导），见 §33；
- **ACL（路径级权限）与锁**（`Lock`/`Unlock` 仍是 `UNIMPLEMENTED`）；
- `SetUserStatus` / `SetUserRole` / `RefreshToken` / `Logout`；
- 注册防刷、审计查询接口（目前审计只写不读）。

## 22. M4 验收记录（2026-11-10，提交 / 更新 / 冲突 / 还原闭环）

### 22.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt` / `clippy -D warnings` / `cargo test --workspace` | 通过，**114 个测试全绿**（本轮未改 Rust 业务代码） |
| `desktop`: `npm run typecheck` | 通过 |
| `desktop`: `npm run smoke` | 通过（起真实 `vcs serve`，走真实 HTTP/2 与真实文件系统） |
| 原生模块 | `cargo build -p vcs-napi` 零警告；`wc` 相关行为全部来自 `vcs-core`（114 个 Rust 测试覆盖） |
| CI | `desktop` job：构建 Rust 二进制 → npm install → typecheck → 闭环冒烟（冒烟内含 `build:native`） |

### 22.2 冒烟覆盖的链路

```
bootstrap 管理员（CLI 直连存储根）→ 启动 vcs serve（真实端口）
→ 登录（JWT）→ 创建仓库（管理员直通）
→ 检出 r0（GetTree + Checkout 对象流 → napi 写 wc.db 与 pristine；校验归属）
→ 写入 202610/summary.txt → 状态 ADD → 离线 diff（+十月汇总 / +第二行）
→ 提交 r1（BeginCommit → PushObjects 1 个对象 → FinalizeCommit）→ 本地干净
→ 用 CLI 扮演「另一个人」从另一目录提交（+extra.txt）→ 服务端到 r2
→ 本地直接提交 → 被拒（「本地 r1 已落后于仓库 r2」）
→ 更新（Update → FetchObjects → napi apply_update）→ r2，新增 1，本地拿到 extra.txt
→ 本地与远端同时改 summary.txt → 远端提交 r3 → 本地更新 → 1 处内容冲突
→ 本地内容保持不变；冲突列表非空；带冲突提交被拒
→ 还原 → 清冲突，summary.txt 回到 r1 基线
→ 再次更新 → oldestRev 落后，补齐 r3 的远端内容（混合版本修复生效）
→ 本地恢复干净；服务端 head=r3
```

### 22.3 界面形态

单窗口三段式：顶栏连接（地址 / 用户名 / 密码 / 当前身份）、左侧仓库列表与新建、右侧工作副本（检出目录 → 变更列表 → 差异面板 → 提交框 → 历史）。
渲染进程零 Node 权限，所有操作经 preload → 主进程 IPC。

### 22.4 本阶段未覆盖

- **冲突只有元数据，没有三栏合并界面**：`wc.conflicts` 已能拿到 base/mine/theirs 三个哈希，界面还没做对比与手工合并；
- **稀疏检出** 已落地（见 §36）；**单文件 update**（对单个路径单独指定目标版本）仍未实现；
- 注册、审批台、成员管理、配额配置页、空间面板、打包与自动更新都还没做；
- 连接使用明文 HTTP/2（`createInsecure`）：仅限本机或内网，对外必须前置 TLS 网关；
- token 只存在主进程内存，重启应用需要重新登录（后续接 `safeStorage`）。

## 23. M4 第三步验收记录（2026-11-10，注册与审批台）

### 23.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt` / `clippy -D warnings` / `cargo test --workspace` | 通过，114 个测试全绿（本轮未改 Rust 代码） |
| `desktop`: `npm run typecheck` | 通过 |
| `desktop`: `npm run smoke` | 通过（新增注册 → 审批 → 设密码 → 建库申请 → 审批 五段） |

### 23.2 新增的界面能力

| 区域 | 能力 |
| --- | --- |
| 登录页 | 「本地账号 / LDAP 账号」tab、用户名 / 密码（默认 30 天免登录，无勾选框）、申请注册（用户名 / 姓名 / 密码 / 理由）、齿轮图标 ⚙（服务器地址设置，平时不展示地址） |
| 主界面顶栏 | 当前用户、会话到期提示、「退出登录」（不展示服务端地址） |
| 仓库面板 | 管理员：直通新建；普通用户：提交建库申请（仓库名 + 用途说明） |
| 审批台（仅管理员） | 待审批注册（只放行、通过即普通用户、拒绝需填原因）、待审批建库（通过 / 拒绝） |

### 23.3 冒烟新增链路

```
register(bob) → 待审批列表里能看到 → approve（不选类型，通过即普通用户）
→ register 直设密码 → 未审批登录被拒 → 审批后同一密码可登录
→ bob 登录成功（role=1，普通用户）
→ bob 申请仓库 bob-repo → 审批前 listRepos 看不到
→ 管理员在待审批列表里看到 → approve → bob 的 listRepos 出现该仓库
→ bob getHead 成功（r0，owner 身份）
```

### 23.4 本阶段未覆盖

- 成员管理页（add/remove/setRole 的 RPC 已就绪，界面还没做）；
- 空间面板（`GetQuota` / `EstimatePurge` / `Purge` / `GetGcStatus` 的 IPC 仍是 `notWired`）；
- 注册防刷（限流、验证码）与「我的申请」状态查询页；
- 冲突三栏合并、稀疏检出、打包与自动更新。

## 24. M4 第四步验收记录（2026-11-10，成员管理）

### 24.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt` / `clippy -D warnings` / `cargo test --workspace` | 通过，114 个测试全绿（本轮未改 Rust 代码） |
| `desktop`: `npm run typecheck` | 通过 |
| `desktop`: `npm run smoke` | 通过（新增成员管理四段） |

### 24.2 新增界面

左侧栏拆成「仓库 + 成员」两块：

| 能力 | 说明 |
| --- | --- |
| 成员列表 | 用户名（姓名）+ 角色下拉 + 移除；owner 行只显示标签，不可操作 |
| 加人 | 按用户名 / 姓名搜索 → 选择角色（writer / reader / maintainer）→ 添加；已是成员的显示「已是成员」 |
| 即时反馈 | 改角色或移除后立刻重新拉取成员列表；降为只读时提示「其手上的提交会话已作废」 |

### 24.3 冒烟新增链路

```
bob 的仓库 bob-repo：alice（管理员）加人前 getHead → REPO_NOT_MEMBER（28）
→ bob 搜到 alice → addMember(writer) → listMembers 里角色=3
→ alice getHead 成功（成员资格才是一切的前提，管理员也不例外）
→ setMemberRole(reader) → 列表里角色=4
→ bob 移除自己 → REPO_OWNER_PROTECTED（31）
→ bob 移除 alice → alice 再 getHead → REPO_NOT_MEMBER（28）
```

### 24.4 本阶段未覆盖

- 空间面板（`GetQuota` / `EstimatePurge` / `Purge` / `GetGcStatus` 仍是 `notWired`）；
- 仓库设置里的配额调整页（`SetRepoQuota` 已可用，界面未做）；
- 冲突三栏合并、稀疏检出、打包与自动更新；
- 成员变更的审计查询界面（审计只写不读）。

## 25. M4 第五步验收记录（2026-11-10，空间治理面板）

### 25.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt` / `clippy -D warnings` / `cargo test --workspace` | 通过，114 个测试全绿（本轮未改 Rust 代码） |
| `desktop`: `npm run typecheck` | 通过 |
| `desktop`: `npm run smoke` | 通过（新增空间治理四段） |

### 25.2 新增界面

侧栏第三块「空间」：

| 能力 | 说明 |
| --- | --- |
| 用量条 | 已用 / 配额上限百分比，85% 起变黄、95% 起变红；文末标注生效来源（单仓库覆盖 / 全局默认 / 系统兜底） |
| 候选目录 | 顶层目录列表，勾选框 + 「可释放（独占，含历史）· 当前（HEAD 字节）」 |
| 预估所选 | dry-run：可释放字节、影响历史版本数、被共享而不会回收的来源 |
| 清理所选 | 确认框写明「生成删除提交 + 是否立即释放 + 不可撤销」；执行后展示新版本号与 GC 实际释放量 |

### 25.3 冒烟新增链路

```
GetQuota → used=578 字节（本仓库可达对象，见 §43），来源=系统兜底
→ ListPurgeCandidates → 202610：可释放 58 / 当前 32
→ EstimatePurge(202610) → 可释放 58 字节，影响 3 个历史版本（未改动数据）
→ Purge(202610, immediate) → 生成 r4
→ GetGcStatus → DONE，清扫 3 个对象，释放 58 字节
→ GetTree(HEAD) → 不再包含 202610/*
→ GetQuota → 本仓库占用 578 → 520 字节
```

### 25.4 本阶段未覆盖

- 仓库设置里的配额调整页（`SetRepoQuota` 已可用，界面未做）；
- 清理记录 / 回收站列举（`purged_paths` 只写不读，没有撤销入口）；
- 保留策略（`retention_policies`）没有任何界面；
- 冲突三栏合并、稀疏检出、打包与自动更新。

## 26. M4 第六步验收记录（2026-11-10，打包与首次运行体验）

### 26.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt` / `clippy -D warnings` / `cargo test --workspace` | 通过，114 个测试全绿（本轮未改 Rust 代码） |
| `desktop`: `npm run typecheck` | 通过 |
| `desktop`: `npm run smoke` | 通过（功能逻辑未变，凭证持久化不影响无界面链路） |
| `npx electron-builder --dir --config.asar=false` | **成功产出 `svn-next.app`**，逐项核对包内文件 |
| 代码签名 | 未做（`identity: null`），产物仅用于内部试用 |

### 26.2 打包产物核对

```
svn-next.app/Contents/Resources/app/
├── dist/main/index.js        主进程
├── dist/main/wc.js           工作副本（加载 native）
├── native/vcs-napi.node      原生模块（11 个导出，Node 直接 require 可加载）
├── proto/repo.proto          gRPC 契约（由 scripts/stage-assets.cjs 暂存）
└── package.json

产物大小 273 MB（含 Electron 运行时 + node_modules 中 @grpc 依赖）
```

### 26.3 首次运行体验

| 场景 | 行为 |
| --- | --- |
| 首次启动 | 无预填，直接登录 |
| 再次启动 | 自动填好服务端地址与用户名；若有加密凭证则直接恢复会话并提示「已用保存的凭证恢复」 |
| 凭证失效 / 钥匙串重置 | 静默清除凭证，回到登录框，不弹错 |
| 系统不支持加密存储 | 不写凭证，界面提示「重启后需要重新登录（连接信息仍会保留）」 |
| 点「断开连接」 | 关闭连接并清除凭证，保留地址与用户名 |

### 26.4 本阶段未覆盖

- **代码签名与自动更新**：需要证书与发布通道，属于交付阶段的工作；
- asar 打包在本次沙箱环境中被文件服务拒绝（`createWriteStream` 到 asar），已用 `--config.asar=false` 验证；`asar: true` 的路径改写逻辑（`app.asar.unpacked`）需要在真实机器上补一次实测；
- 应用图标仍是 Electron 默认图标；
- 冲突三栏、仓库配额设置页、回收站与保留策略界面。

## 27. M4 第七步验收记录（2026-11-10，冲突三栏合并）

### 27.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt` / `clippy -D warnings` | 通过 |
| `cargo test --workspace` | **118 个测试全绿**（`vcs-core` 63，本轮新增 4 个冲突相关单测） |
| `desktop`: `npm run typecheck` | 通过 |
| `desktop`: `npm run smoke` | 通过（新增三栏合并、第二次冲突还原两段） |

### 27.2 新增能力

| 层 | 内容 |
| --- | --- |
| `vcs-core` | `ConflictRecord` / `ConflictChoice`、`conflict_records`、`conflict_record`、`resolve_conflict`、`advance_normal_bases`；`apply_update` 冲突时缓存 theirs |
| `vcs-napi` | `wcConflictDetail`（三方内容，Buffer）、`wcResolveConflict`、`wcAdvanceBase` |
| 桌面端 | 变更列表里冲突项点开后是**三栏**（base / mine / theirs）+ 可编辑合并结果 + 四个动作按钮；二进制文件禁用文本合并 |
| `flow` | update 成功后推进干净条目的基线版本，使 `oldest_rev` 收敛 |

### 27.3 冒烟新增链路

```
冲突产生（本地改了 summary.txt，远端也改了）
→ 带冲突提交被拒
→ conflictDetail：base=「十月汇总/第二行」 mine=「本地改的」 theirs=「远端改的」（全程离线）
→ resolveConflict(custom, "合并结果：本地+远端")
→ 冲突清除，status 显示 MODIFY（待提交）
→ 提交 r4 → 下载服务端对象校验内容一致
→ 第二次冲突（本地/远端各改一次）→ 还原清冲突
→ 再 update：oldestRev 从旧基线追平到 r5，内容补回「远端第二次」
```

### 27.4 本阶段未覆盖

- 行级三栏合并（现在展示整份内容，没有逐行对齐高亮）；
- 「我的申请」状态页、回收站与撤销清理、仓库配额设置页；
- 代码签名与自动更新。

## 28. M4 第八步验收记录（2026-11-10，回收站与撤销清理）

### 28.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt` / `clippy -D warnings` | 通过 |
| `cargo test --workspace` | **121 个测试全绿**（`vcs-server` 43，本轮新增 3 个回收站集成测试） |
| 契约 | `proto/repo.proto` 新增 `ListPurgedPaths` / `RevertPurge` 两个 RPC 与三条消息；契约测试仍通过 |
| `desktop`: `npm run typecheck` | 通过 |
| `desktop`: `npm run smoke` | 通过（新增回收站两段） |
| CI CLI 冒烟 | 通过（新增 `purged` / `unpurge` 断言） |

### 28.2 新增能力

| 层 | 内容 |
| --- | --- |
| 契约 | `PurgedPathInfo`、`ListPurgedPaths`、`RevertPurge` |
| `vcs-server` | `list_purged_paths`（成员可见）、`revert_purge`（写权限；恢复为新提交；内容缺失返回 `CONTENT_PURGED`） |
| `vcs-grpc` | 两个 RPC 的适配 |
| CLI | `vcs purged <repo>`、`vcs unpurge <repo> <purge_id>` |
| 桌面端 | 空间面板下新增「回收站」：路径 + 状态（宽限期 / 已生效 / 已撤销）+ 撤销按钮 |

### 28.3 冒烟新增链路

```
（桌面）清理 202610 到回收站（immediate=false）
→ ListPurgedPaths：1 条 pending
→ RevertPurge → 新版本 r7，HEAD 里重新出现 202610/summary.txt，内容仍是「远端第二次」
→ 记录状态变 reverted
→ 再次立即清理（immediate=true）→ GC 清扫 5 个对象
→ ListPurgedPaths：新记录 active
→ RevertPurge → CONTENT_PURGED（"有 2 个对象已被 GC 物理回收"），记录保持 active

（CLI）vcs purged 显示「已生效」 → vcs unpurge 同样失败退出
```

### 28.4 本阶段未覆盖

- 保留策略（`retention_policies`）的界面与自动执行；
- 仓库配额设置页（`SetRepoQuota` 可用未接 UI）；
- 回收站的「彻底删除」动作（现在是等 GC，或立即释放后自动清空）；
- 行级三栏合并、代码签名与自动更新。

## 29. M4 第九步验收记录（2026-11-10，保留策略）

### 29.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt` / `clippy -D warnings` | 通过 |
| `cargo test --workspace` | **124 个测试全绿**（`vcs-server` 46，本轮新增 3 个保留策略集成测试） |
| 契约 | 新增 `RetentionPolicyInfo` 等 6 条消息与 4 个 RPC；契约测试通过 |
| `desktop`: `npm run typecheck` | 通过 |
| `desktop`: `npm run smoke` | 通过（新增保留策略一段） |
| CI CLI 冒烟 | 通过（新增 `retention-set/list/apply` 断言） |

### 29.2 新增能力

| 层 | 内容 |
| --- | --- |
| 契约 | `ListRetentionPolicies` / `UpsertRetentionPolicy` / `DeleteRetentionPolicy` / `ApplyRetention` |
| `vcs-server` | `list_retention_policies`、`upsert_retention_policy`（校验正则与至少一条限制）、`delete_retention_policy`、`apply_retention`（并集语义 + dry-run 保护）、`retention_candidates`、`purge_estimate` 抽取 |
| CLI | `retention-list` / `retention-set` / `retention-rm` / `retention-apply` |
| 桌面端 | 空间面板「保留策略」：策略列表（模式 + 规则 + 状态）、新建表单（正则 / 保留个数 / 字节上限 / 天数 / 允许自动删除）、评估与执行按钮 |

### 29.3 冒烟新增链路

```
（桌面）建 archive 仓库并归档 202609/202610/202611 → r1
→ 保存策略 ^20\d{4}$ keep_months=2（默认 dry_run）
→ 预览：候选 202609，可释放 18 字节，未产生提交
→ 试图执行 → INVALID_ARGUMENT（策略是 dry-run）
→ 把策略切成可执行 → 执行 → r2，HEAD 里只剩 202610/202611
→ 再次评估：无候选

（CLI）retention-set 默认仅预览 → retention-apply --dry-run 列出 202609
→ 不带 --dry-run 执行 → 被拒（"所有生效的策略都处于 dry_run"）
```

### 29.4 本阶段未覆盖

- 保留策略的**自动定时执行**（现在需要手动触发；设计 9.7 的"到期自动执行"需要后台任务，与 GC 的异步 worker 一起做更合理）；
- 通知（清理前提醒 / 执行后汇总）；
- 子目录粒度与按文件规则；
- 仓库配额设置页、代码签名与自动更新。

## 30. M4 第十步验收记录（2026-11-10，配额设置页与后台维护）

### 30.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt` / `clippy -D warnings` | 通过 |
| `cargo test --workspace` | **127 个测试全绿**（`vcs-server` 49，本轮新增 3 个维护 / 宽限期测试） |
| `desktop`: `npm run typecheck` | 通过 |
| `desktop`: `npm run smoke` | 通过（新增配额设置一段） |
| CI CLI 冒烟 | 通过（新增 `vcs maintenance`） |

### 30.2 新增能力

| 层 | 内容 |
| --- | --- |
| `vcs-server` | `run_maintenance`（转正到期清理 + 全库 GC）、`promote_pending_purges` 抽出、`set_repo_grace_days`、`purge` 改为按 `repos.grace_days` 计算宽限期 |
| `vcs-grpc` | `ServeConfig.maintenance_interval_secs`，由 `vcs serve --maintenance-interval` 传入（默认 300 秒，0 关闭）；定时器在 `spawn_blocking` 里跑维护 |
| CLI | `vcs maintenance`：手工触发一次，输出转正条数 / 清扫对象数 / 释放字节 |
| 桌面端 | 空间面板「配额…」弹窗：全局默认（仅管理员可改）+ 本仓库配额（覆盖 / 恢复继承），并显示生效值与来源 |

### 30.3 冒烟新增链路

```
（桌面）全局默认从 0 改为 2 MiB
→ 未核定的 reports 仓库生效来源变成「全局默认」(2)
→ 给 reports 设 1 MiB 覆盖 → 来源变「单仓库覆盖」(1)，生效上限 1 MiB
→ 恢复继承 → 来源回到 (2)

（CLI）vcs maintenance → 输出「维护完成：转正 N 条，清扫 M 个对象，释放 X 字节，覆盖 K 个仓库」
```

### 30.4 本阶段未覆盖

- ~~保留策略的自动执行~~：已在 §31 通过「系统身份」落地（定时任务会执行非 dry_run 的策略）；
- `set_repo_grace_days` 已可用但**没有 RPC 与界面**（服务端 API 就绪，等需要时再接）；
- 维护任务不在 `gc-status` 里可见（系统级任务，不归属仓库）；
- 代码签名与自动更新、应用图标。

## 31. M4 第十一步验收记录（2026-11-10，系统身份与保留策略自动执行）

### 31.1 检查项

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt` / `clippy -D warnings` | 通过 |
| `cargo test --workspace` | **130 个测试全绿**（`vcs-server` 52，本轮新增 3 个系统身份 / 自动执行测试） |
| `desktop`: `npm run typecheck` | 通过 |
| `desktop`: `npm run smoke` | 通过（未改动桌面链路，回归通过） |
| CI CLI 冒烟 | 通过（策略切可执行 → `vcs maintenance` → `purged` 里出现 202609） |

### 31.2 新增能力

| 层 | 内容 |
| --- | --- |
| `vcs-server` | `ActorKind` / `Session::system()` / `is_system()`；成员门与角色门对系统身份放行（10 处显式标注）；`apply_retention_all` / `apply_retention_auto`；`MaintenanceReport` 增加 `retention_repos` / `retention_paths` |
| `vcs-cli` | `vcs maintenance` 输出加入保留策略统计 |
| `vcs-grpc` | 后台维护日志加入保留策略清理数量 |

### 31.3 冒烟新增链路（CI）

```
retention-set（默认仅预览）→ retention-apply 被拒（INVALID_ARGUMENT）
→ retention-set --execute（切成可执行）
→ vcs maintenance
   维护完成：保留策略清理 1 个仓库（1 个目录），转正 0 条清理记录，清扫 0 个对象…
→ vcs purged monthly → 出现 202609（宽限期内，可撤销）
```

### 31.4 本阶段未覆盖

- 保留策略的**定时调度粒度**：目前与 GC 共用同一个 tick（默认 300 秒），没有按策略单独排期；
- 系统身份尚未覆盖「备份 / 对账」这类将来的无人任务（目前只用于维护链路）；
- `set_repo_grace_days` 仍无 RPC / 界面；
- 代码签名与自动更新、行级三栏合并。

## 32. 打包流水线（未签名）

### 32.1 触发方式

| 方式 | 行为 |
| --- | --- |
| 打 tag（`v*`） | 三平台构建 + 上传 artifact + **创建 GitHub Release** 并把包装上去 |
| 手动 `workflow_dispatch` | 只构建并上传 artifact，不发 Release（避免误发） |

日常 push 不触发——三平台打包各要几分钟，不该占用每次提交的反馈时间。

### 32.2 每个平台做什么

```
checkout → Rust 工具链 + 缓存 → Node 22 + npm 缓存
→ npm ci
→ [Windows] 用 node-gyp 缓存里的 node.lib 设置 RUSTFLAGS
→ [Linux]  装 libfuse2t64（ubuntu-24.04 默认没有，AppImage 工具会失败）
→ npm run stage（cargo build 原生模块 + 复制 proto）→ npm run build（tsc）
→ electron-builder --publish never
→ 上传 dmg / zip / exe / AppImage
```

产物：macOS `dmg` + `zip`、Windows `nsis` + `zip`、Linux `AppImage`（deb 需要额外系统工具，收益不大，未纳入）。

### 32.3 三个平台相关的坑（都已在工作流里处理）

| 问题 | 处理 |
| --- | --- |
| macOS 构建时尝试签名 | `CSC_IDENTITY_AUTO_DISCOVERY=false` + 配置里 `identity: null`，日志会显示 "skipped macOS code signing" |
| Windows MSVC 链接缺 `node.lib` | `napi-build` 只处理 windows-gnu；MSVC 需要 `node.lib`。用 `node-gyp install` 拉进缓存后递归查找，再通过 `RUSTFLAGS=-C link-arg=<node.lib>` 交给链接器 |
| ubuntu-24.04 缺 libfuse2 | AppImage 打包工具需要 `libfuse.so.2`，先 `apt-get install libfuse2t64`（回退 libfuse2） |
| Electron 二进制重复下载 | `ELECTRON_SKIP_BINARY_DOWNLOAD=1`：electron-builder 自己会拉运行时，`node_modules/electron` 里那份不必再下 |

### 32.4 本地验证到哪一步

| 步骤 | 结果 |
| --- | --- |
| `npm ci`（锁文件一致性） | 通过（把 `electron-builder` 补进了 devDependencies 与 lock；此前它只在 node_modules 里，CI 会找不到） |
| `npm run stage && npm run build` | 通过 |
| `electron-builder --publish never`（asar 关闭） | 通过，产出 `svn-next-0.1.0.dmg` / `-mac.zip` / blockmap |
| `electron-builder`（asar 开启） | **未在本地验证**：本机沙箱的文件服务拒绝写 asar（`createWriteStream` 被 broker 拒绝，加沙箱豁免也无效）。CI 上会走 asar 路径，首次跑通即为验证 |

### 32.5 已知限制

- **未签名**：macOS 首次打开需右键 → 打开（或 `xattr -dr com.apple.quarantine`），Windows 会出现 SmartScreen「未知发布者」。Release 说明里已写明；
- **架构取决于 runner**：`macos-latest` 目前是 arm64，因此 mac 产物是 arm64；要同时出 x64 需要加 `--x64` 并为原生模块交叉编译（`cargo build --target x86_64-apple-darwin`），本轮未做；
- **无自动更新**：需要更新服务器与签名，属于交付阶段的事；
- 工作流本身尚未在 GitHub 上跑过（本机无法执行 Actions），首次运行可能需要微调缓存路径或系统依赖。

---

## 33. 首位用户引导与 LDAP 接入（2026-11-12）

### 33.1 需求与结论

需求原话：**「第一个注册或者第一个使用 LDAP 登录的用户就自动成为管理员」**。本轮同时把 LDAP 登录从「协议已定义、实现 `UNIMPLEMENTED`」推到可用。

- 两条入口共用 `ServerStore::first_user_slot()`：在 `BEGIN IMMEDIATE` 写事务里判定「用户表为空且没有引导审计记录」，谁先落库谁拿走唯一的管理员名额；跨 CLI / gRPC 进程互斥，删掉首用户也不会重发名额。
- `init-admin` 从「部署前置条件」降级为可选预置 / 救援：只在没有**可登录**管理员时可用；首位注册者没设密码时可用同名 `init-admin` 重置口令，避免 token 丢失导致全库锁死。
- 首位注册也在表单里设置密码：申请单直接 `approved`，注册完即可登录，`RegisterResponse` 不再携带任何凭证。
- 首位 LDAP 用户由 `login_ldap()` 直接建 `ACTIVE` + `admin` 映射并签发 JWT；之后 JIT 用户按 `ldap_group_roles` 取初始角色（未命中 `readonly`），**已有账号角色以本地为准**，防目录侧组调整把引导管理员降级。

### 33.2 改动范围

| 层 | 内容 |
| --- | --- |
| `vcs-core::auth` | `seal_secret` / `open_secret`：HMAC-SHA256 keystream + encrypt-then-MAC，加密 LDAP bind 密码（域分隔，密钥来自 `server.secret`） |
| `vcs-server/src/ldap.rs`（新） | `ldap3 0.11`（sync + `tls-rustls`）：LDAPS / StartTLS、RFC 4515 转义、服务账号 bind → 搜索用户 → 二次 bind、组查询、连通性测试；默认校验证书，连接/操作各 5 秒超时 |
| `vcs-server::ServerStore` | `register` 返回 `RegisterOutcome`（首位自动批准）；`login_ldap` JIT；LDAP 配置读写 / 组映射 / 权限；`bootstrap_admin` 救援；`first_user_slot` |
| `vcs-grpc` | `Login` 的 LDAP 分支（`spawn_blocking` 做同步 bind）、`Get/Update/TestLdapConfig` 三个 RPC、`RegisterResponse` 新字段 |
| `vcs-cli` | `register` 打印首位 token；`login --ldap`；`ldap-config` / `ldap-show` / `ldap-test` |
| `desktop` | 登录页账号类型 tab（LDAP 账号）、打包期默认地址 + 设置覆盖、注册表单直接收密码（首位注册后自动回填用户名）、管理员「目录设置」面板（配置 + 测试连接） |

### 33.3 协议变更（只新增字段，编号不复用）

| 消息 | 新增 |
| --- | --- |
| `RegisterResponse` | `auto_approved=6`、`granted_role=7`（原 4/5 的一次性 token 字段已 reserved） |
| `LdapConfig` | `group_roles=12`（新 `GroupRole{group_dn, role}`）；`tls_mode` 注释明确禁止明文 |
| `GetLdapConfigResponse` | `bind_password_set=3` |

`desktop/proto/repo.proto` 副本同步更新；`ErrorCode` 编号未动，契约测试保持全绿。

### 33.4 安全边界

- **抢注风险**：空库且开放注册时，最先到达的人拿走管理员。缓解：名额事务内只发一次 + 引导审计 + 抢先执行 `init-admin` 可关闭该入口；对公网暴露的场景应前置 TLS 网关并先预置管理员。
- 目录不可用只返回 `LDAP_UNAVAILABLE`，本地账号不受影响；用户不存在与口令错误统一 `INVALID_CREDENTIALS`。
- bind 密码明文既不落盘也不回传（`server.db` 二进制检索断言）；读取接口返回 `bind_password_set` 而非密码。
- 目录配置 / 测试接口要求 `admin` + `admin` scope；CLI 本机运维通道（`actor=None`）与 `init-admin` 同级权限。

### 33.5 验收与遗留

| 检查项 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（零警告） |
| `cargo test --workspace` | 通过：新增首位注册 / LDAP 首用户 / 名额互斥 / 配置加密 / 组映射 / 权限 / gRPC 端到端首用户注册等用例 |
| `desktop` 的 `npm run typecheck` | 通过 |
| `desktop` 冒烟 | 增加断言：已有管理员时注册不自动批准、不返回 token |

遗留：真机 / mock 目录的端到端 bind 测试、目录连接池、嵌套组解析、注册接口限流。当前 LDAP 测试用注入 `DirectoryUser` 覆盖业务层，目录协议层覆盖转义、URL 与配置校验。

---

## 34. M5：管理端 Web 化、桌面端职责收敛与菜单式布局（2026-11-12）

### 34.1 诉求与边界判断

用户要求：管理端单独做 Web 页面并集成进 `vcs`；桌面端只提供仓库使用功能；客户端界面没有菜单、布局混乱，需要优化。

边界按「是否需要治理权限」切分，而不是按 proto 里的 service 名：

| 移到 Web 管理端 | 留在桌面端 |
| --- | --- |
| 审批台（注册 / 建库）、LDAP 目录设置、管理员直通新建、全局与单仓库配额核定、成员增删与角色、空间治理（清理 / 回收站 / 保留策略 / GC）、全库用户与仓库视图 | 登录页登录 / 注册、默认 30 天免登录、退出登录、提交建库申请、仓库列表与选择、检出 / 状态 / diff / 冲突三栏 / 提交 / 更新 / 还原 / 历史、**只读**容量条 |

桌面端原来的「成员」「空间」两个大面板占了渲染层近 500 行，且 `applyRole` 只隐藏管理员专属入口、对所有角色都展示了治理面板——这正是「混乱」的根源。剥离后 `applyRole` 不再需要，`guard()` 里误嵌入的重复 `bootstrap()`（每次点击按钮都会重跑会话恢复）也一并修掉。

### 34.2 服务端：一个二进制同时跑 gRPC 与 HTTP

| 位置 | 改动 |
| --- | --- |
| `crates/vcs-grpc/src/admin.rs`（新） | axum 0.7 路由 + 约 40 个 JSON 接口；`include_str!` 把 `admin_assets/{index.html,app.js,styles.css}` 编进二进制，无需静态文件服务器 |
| `crates/vcs-grpc/src/lib.rs` | `ServeConfig.admin_listen: Option<SocketAddr>`；`serve()` 用 `tokio::select!` 同时驱动 gRPC 与 HTTP，任一退出即结束进程 |
| `crates/vcs-cli/src/main.rs` | `--admin-listen`（默认 `127.0.0.1:8080` / `VCS_ADMIN_LISTEN`）与 `--no-admin`（`VCS_NO_ADMIN`） |
| `crates/vcs-server/src/admin.rs`（新） | `AdminOverview` / `AdminUser` 与 `admin_overview` / `admin_list_users` / `admin_list_repos` / `admin_set_user_status` / `admin_set_user_role`；补上了原先 gRPC `SetUserStatus`/`SetUserRole` 未落地的业务方法 |

关键决策：

- **先绑定 HTTP 再拉起 gRPC**。管理端口被占用时立刻失败，避免「gRPC 就绪但管理页面没起来」的半残状态；冒烟脚本用 `--no-admin` 或随机端口，不抢固定 8080。
- **不引入新的认证体系**。管理端登录复用 `ServerStore::login` / `login_ldap` 签发的同一份 JWT，请求头与 gRPC 一样是 `Authorization: Bearer`；每个 `/api/*` 都校验 token 且要求 `role == Admin`，非管理员登录直接拒绝。
- **仓库级治理用 `Session::system()`**。成员门的设计是「全局 admin 也不能绕过」，但管理后台必须能治理任意仓库。做法是：中间件先完成管理员鉴权，再克隆会话、把 `kind` 标成 `System`（user_id 保留，审计仍是真人）。`ServerStore` 的成员管理三处与 `list_members` 增加 system 例外；桌面端 / gRPC 客户端拿不到 system 身份，成员门不变。
- **状态 / 角色变更递增 `token_version`**，停用或降级的账号已签发 JWT 立即失效；禁止停用自己、禁止动最后一个可用管理员。
- 存储调用一律走 `spawn_blocking` 并在闭包内取锁，避免阻塞 tokio worker；注意 `std::sync::Mutex` 不可重入，不在 `match` 表达式里直接持有 guard。
- **切页即加载**。`setView()` 按视图分派 loader，导航只切换 class + 请求数据；空间治理页因此不再单独放「加载」按钮（2026-11-18 去掉），仓库下拉的 `change` 也直接触发重载，只有表单提交 / 清理 / GC 这类动作后由代码显式 `loadSpace()` 刷新。

### 34.3 桌面端：菜单式布局

顶部连接条 + 左侧垂直菜单（**工作副本 / 仓库 / 账号**）+ 右侧单一内容视图，菜单切换只切 class、不发请求；未登录默认「账号」，登录 / 恢复会话后切「工作副本」，断开回「账号」。管理面板、配额弹窗、LDAP 表单、审批台全部删除；`main/index.ts` 与 `preload/index.ts` 的通道从 52 个精简到 23 个（同时清掉 preload 里重复的成员接口声明），`client.ts` 的方法全部保留——冒烟脚本直连它，不经过 IPC。

`smoke-ui.cjs` 的 `domIds > 50` 阈值随页面瘦身调整为 `> 25`；`.brand` / `#target` / bootstrap 回填等断言保持原样。

### 34.4 验收

| 检查 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` / `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `cargo test --workspace` | 通过（含 `system_session_cannot_be_authenticated` 等既有权限用例） |
| `npm run typecheck` / `npm run build` / `npm run smoke:ui` | 通过（UI 冒烟 `pass:true`，`apiKeys=23`） |
| `npm run smoke` | 通过（提交 / 冲突 / 审批 / 成员 / 空间治理 / 配额全链路；脚本带 `--no-admin`） |
| `npm run smoke:admin`（新，已接入 CI） | 通过：静态页、未登录拦截、错口令、管理员登录、全库视图、直通建库、任意仓库成员、配额覆盖、建号 / 停用、无效 token |

### 34.5 遗留

- 管理端是**明文 HTTP**，默认只绑本机；跨机必须 `--admin-listen 0.0.0.0:8080` 并前置 TLS 网关。
- 登录令牌存浏览器 `localStorage`（请求走 `Authorization` 头而非 Cookie，因此没有 CSRF 面），但没有服务端会话撤销；停用账号靠 `token_version` 立即失效。
- 用户列表 / 审批列表是单次上限查询（500 / 200 条），没有分页与搜索。
- 管理端没有真实浏览器自动化用例，当前用 HTTP 层冒烟覆盖；`vcs serve` 的 `--admin-listen :0` 场景没有对外暴露实际绑定端口。

## 35. 全局身份收敛为「普通用户 / 管理员」（2026-11-13）

原来的 `Role { Readonly, Writer, Admin }` 把「能不能写」当成了全局身份，和逐仓库的成员角色（`owner / maintainer / writer / reader`）叠在一起，同一个概念说了两遍：一个 `writer` 身份的账号在没被加入的仓库里照样什么都不能做，而一个 `readonly` 身份的账号只要成了某仓库的 owner 就照样能写。本轮把全局身份收敛成只有两种，读写权限**只**由成员角色决定。

### 35.1 模型

| 层 | 取值 | 决定什么 |
| --- | --- | --- |
| 全局身份 `Role` | `User`（普通用户）/ `Admin`（管理员） | 能否做**全局治理**：审批注册与建库、用户启停与改身份、LDAP 配置、直通建库、配额核定、Web 管理端登录。与仓库读写无关 |
| 仓库成员角色 `RepoMemberRole` | `owner` / `maintainer` / `writer` / `reader` | **这个仓库里能做什么**：检出、提交、清理、管成员。逐仓库独立授予 |

### 35.2 改动点

| 位置 | 改动 |
| --- | --- |
| `crates/vcs-core/src/lib.rs` | `Role` 只留 `User`（默认）/ `Admin`；新增 `is_admin()` |
| `proto/repo.proto` | `Role { ROLE_UNSPECIFIED, ROLE_USER=1, ROLE_ADMIN=3 }`，`ROLE_WRITER` 的编号 2 标 `reserved`；`ApproveRegistrationRequest.role` 标 `reserved 2` |
| `schema/server.sql` | `users.role` 默认 `user`、约束 `IN ('user','admin')`；`ldap_group_roles.role` 同 |
| `crates/vcs-server/src/lib.rs` | `role_to_str` / `parse_role`（老值 `readonly` / `writer` 统一读成 `user`）/ `role_rank`；`approve_registration(actor, request_id)` 去掉角色参数，落库固定 `role='user'`；注册待审账号也按 `user` 建；LDAP 组映射未命中给 `User`。新增 `migrate_user_roles()` 老库升级 |
| `crates/vcs-grpc/src/{lib,admin}.rs` | 枚举转换按两个取值；`ApproveRegistration` 不再读角色；`/api/registrations/:id/approve` 不收角色；LDAP 组映射文案改为 `组DN=admin|user` |
| `crates/vcs-cli/src/main.rs` | `register-approve <id>`（去掉 `--role`）、`user-create --role user|admin`（默认 `user`） |
| 管理端页面 | 审批台注册卡片去掉角色下拉；用户页「身份」下拉只有普通用户 / 管理员；直接建号的「身份」同 |
| 桌面端 | `client.approveRegistration(requestId)` 去掉角色参数；LDAP 组映射 DTO 注释改为 1 普通用户 / 3 管理员 |

### 35.3 老库升级

SQLite 改不了已存在的 `CHECK`，所以 `migrate_user_roles()` 重建 `users` 与 `ldap_group_roles` 两张表：`readonly` / `writer` → `user`，`admin` 保持。重建期间临时 `PRAGMA foreign_keys=OFF`（`pat_tokens.user_id` 指向 `users`，不关掉会级联删令牌），结束后恢复并重建两个索引。检测方式是读 `sqlite_master` 里 `users` 的 DDL，含 `'readonly'` 才迁——新库与已迁移库直接跳过，重复启动无副作用。已在 3 用户 + 1 令牌 + 2 条组映射的旧库上验证：身份收敛正确、令牌与索引都在、`foreign_key_check` / `integrity_check` 通过。

### 35.4 验收

| 检查 | 结果 |
| --- | --- |
| `cargo test --workspace` | 通过（146 例；LDAP 用例改为验证组映射给 `admin`、先建号后加组不提升） |
| `npm run smoke` | 通过：审批通过后 `bob` 的 role 断言为 1（普通用户） |
| `npm run smoke:admin` | 通过：直接建号改用 `role=user`，审批台 / 用户列表无角色下拉 |
| 旧库升级 | 手工构造旧 schema 的 `server.db` 后 `vcs server info` 触发迁移，幂等 |

## 36. 稀疏检出（2026-11-16）

### 36.1 契约与规则

proto 里 `CheckoutRequest.paths` / `GetTreeRequest.paths` 的「稀疏路径，空表示全部」语义从预留变成实装；**没有改 proto、没有加 RPC**。`UpdateRequest.bases[].path` 复用为稀疏前缀：客户端把每条规则作为一条基线送给服务端，服务端只算这些路径的差异；`path` 为空仍是老客户端的整库语义，向后兼容。`Depth` 四态仍未启用，`GetTree` 遇到非 `INFINITY` 依旧返回 `INVALID_ARGUMENT`。

规则是「要检出的路径前缀」白名单，相对仓库根、`/` 分隔：`src` 覆盖整棵子树，`README.md` 也可以作为精确的单文件规则。**空规则 = 全量检出**，老工作副本读不到 `meta.sparse_rules` 时自然降级为全量，不需要数据迁移。规则在 `vcs-core::sparse::SparseRules` 里统一规范化（防目录穿越、去重、排序、删掉被更短前缀覆盖的冗余项），JSON 字符串数组存进 `wc.db` 的 `meta` 表——不新开表就是为了让老库零迁移。

### 36.2 四层防线

| 层 | 落点 | 作用 |
| --- | --- | --- |
| 服务端 | `vcs-server::get_changes_under` + `vcs-grpc` 的 `Checkout` / `GetTree` / `Update` | Checkout 对象流、GetTree 清单、Update 差异都按前缀过滤，稀疏副本不会下载整库对象 |
| 工作副本 | `WorkingCopy::checkout_with_rules` / `apply_sparse_rules` / `apply_update` | 检出时再挡一道规则外文件；apply_update 也独立过滤，上层漏过滤也撑不成全量；status / local_changes 忽略规则外的磁盘文件 |
| 客户端编排 | `desktop/src/main/flow.ts`、`client.ts` | `getTree` / `downloadObjects` / `update` 透传规则；调整规则时只补拉「新规则相对旧规则多出来」的前缀，收窄不联网 |
| 界面 | 桌面端「稀疏检出」卡片 | 从仓库 HEAD 的扁平路径推导可展开目录树，勾选目录 → 规则；检出时带上，已检出后点「应用规则」增量调整 |

`apply_sparse_rules` 是唯一能改动已有副本的入口：**绝不 `DELETE FROM entries` 重铺**。它只补拉「旧规则没有、新规则有、本地还没有条目」的路径，移除前用 `status_with(true)` 全量校验——受版本控制的条目只要有本地改动或冲突就整笔拒绝（`PathConflict`），用户自己的未受控文件不会被删。

移除条目后目录由下往上收（`prune_empty_dir`）：**文件走了，空壳目录也跟着走**，多级子目录逐层递归，不是只试一次 `remove_dir`。判据刻意保守——子树里只要还有一个非操作系统文件（用户自己的产物、日志）就整棵保留、连里面的 `.DS_Store` 都不动，并在 `SparseOutcome.kept_dirs` 里点名，CLI / 桌面端据此提示「为什么这个文件夹还在」；只有「除了空子目录和操作系统元数据（`.DS_Store` / `Thumbs.db` / `desktop.ini`）之外什么都没有」时才连元数据一起删掉目录。macOS 的 Finder 只要打开过目录就会写 `.DS_Store`，不认这类文件，用户看到的就是「文件删了、空文件夹赖着不走」。

### 36.3 入口

- CLI：`vcs checkout <repo> <dir> --paths src,docs/api.md`（可重复 / 逗号分隔）、`vcs sparse show <dir>`、`vcs sparse set <dir> --paths ...`（不带 `--paths` 恢复全库）。`vcs update` 自动按 `wc.db` 里的规则收敛。
- 桌面端：「稀疏检出」卡片的目录树勾选（这张卡片跟着「检出」卡片走，平时不占版面；已有工作副本时点上下文条「检出」露出，在里面勾新规则再点「应用规则」）；父目录勾中后子项自动选中且不可单独取消；「全库检出」一键清空。
- 调整规则不属于管理员审批 / 配额范畴，纯客户端本地行为，服务端只按请求里的路径前缀提供数据。

### 36.4 验收

`cargo test --workspace`（core 新增 6 组规则单测 + 7 组工作副本稀疏单测，含「多级空目录逐层收干净」「只剩 `.DS_Store` 也算空」「目录里还有用户文件则保留并点名」三条回归；server 新增 `get_changes_under` 前缀边界用例；e2e 新增带 `paths` 的 Checkout 流 / GetTree 断言）、`cargo clippy -D warnings`、`cargo fmt --check`、`npm run build` / `smoke:ui`（新增目录树勾选、规则规范化、检出参数传递断言）/ `smoke` / `smoke:admin` 全通过；另用真实 CLI 走完「稀疏检出 → 扩大 → 恢复全库 → 收窄 → 造新版本后 update 仍稀疏 → 脏条目被拦下」闭环。

## 37. 检出目录被删后的自愈（2026-11-16）

### 37.1 问题

用户检出后把整个检出目录删掉，回到仓库页刷新：界面上仍挂着一份「已检出」的工作副本；点「扫描」时，napi 里的 `open()` 是「没有 `.vcs/wc.db` 就 `WorkingCopy::create`」语义，于是**被删掉的目录连同 `.vcs/wc.db` 被原样建了回来**，凭空多出一份空工作副本——比直接报错更难解释，也让人以为文件还在。

### 37.2 两条约束

| 层 | 改动 | 理由 |
| --- | --- | --- |
| napi | 拆出 `open_or_create` / `open_existing`：只有 `wc_checkout` 能新建，`wc_info` / `status` / `diff` / `local_changes` / `conflicts` / `conflict_detail` / `mark_committed` / `apply_update` / `advance_base` / `revert` / `resolve_conflict` / `apply_sparse_rules` 一律走 `open_existing`，缺 `wc.db` 就报 `InvalidSession: … 不是有效的工作副本` | 读操作本来就不该写盘；把「建」的权限收在一个入口，别的地方想建也建不出来 |
| 主进程 | 新增 `vcs:verifyRepoDirs`（逐个看 `.vcs/wc.db`，把失效登记摘掉并落盘，回传被摘掉的路径）；`vcs:status` 遇到失效目录回 `missing: true` 而不是抛错；`vcs:diff` 同理返回空表 | 渲染进程不碰文件系统，「目录还在不在」必须由主进程判；顺手把 `settings.json` 里的虚空路径清掉 |
| 界面 | 刷新仓库页先 `syncWorkingCopies()`：被摘掉的是当前那份就退到同仓库剩下的第一份（一份不剩回到检出引导，并提示移除了哪些路径）；`refreshStatus` 见到 `missing` 走 `forgetMissingWorkingCopy` 摘登记，**绝不重新检出** | 删掉的东西不该被一次「扫描」悄悄建回来；「移出列表」「目录已失效」共用同一段摘登记逻辑，只差提示语 |

权衡：外接卷没挂载时目录同样「不存在」，绑定会被一起摘掉。可以接受——重新挂载后用「选择…」选回该目录即可接上（只读探测 `wc.db`，不重铺），而留在列表里一条指向虚空的路径只会让人反复点到「扫描」。

### 37.3 验收

`cargo build -p vcs-napi` 后用原生模块直接验证：`wcStatus` / `wcInfo` / `wcDiff` / `wcConflicts` / `wcLocalChanges` 在不存在目录上均抛 `InvalidSession` 且**目录未被创建**，`wcCheckout` 仍能正常铺盘。`npm run smoke:ui` 新增两条断言（刷新只摘失效登记并退到 `/tmp/wc-live`；扫描已删除目录后登记清空、回到检出引导、`vcs:checkout` 一次都不多发）；`npm run smoke` 新增一步「删掉检出目录 → 5 个入口全部报错且目录没有被重建」。`cargo fmt --check` / `cargo clippy -p vcs-napi -D warnings` / `npm run typecheck` / `npm run build` 均通过。

## 38. 工作副本自动刷新，去掉「重新扫描」（2026-11-17）

### 38.1 问题

上下文条上原本并排两个「刷新一次」的入口：仓库标题行的「刷新」（重拉仓库列表 + 容量 + 历史 + 顺带扫描）和工作副本条上的「重新扫描」（只扫当前目录）。前者是后者的超集，用户看不出重轻，而**真正每天要做的那件事——「我在外面改完文件，界面跟上」——却要点一次按钮**。把「看新状态」交给用户记着，本身就是设计错误：变更由磁盘上的文件决定，不由界面决定。

### 38.2 做法

| 时机 | 说明 |
| --- | --- |
| `window.focus` / `visibilitychange` | 从编辑器 / 终端切回窗口，最常见的一次刷新 |
| 切回「工作副本」tab | 在历史 / 容量页停留一阵后回来 |
| 可见时每 8 秒轮询 | 窗口一直开着、文件由构建脚本改写时也能跟上 |

按钮直接删掉（`#refresh-status`），仓库标题行的「刷新」保留为需要重拉元数据时的手动入口。

自动刷新能一直开着，靠三条约束：

| 约束 | 做法 | 理由 |
| --- | --- | --- |
| 不重绘没变的界面 | `statusSignature(rev, entries, conflicts)` 做指纹，指纹相同就不碰 DOM（`renderChanges` / `renderWcBar` 都不调用） | 轮询每 8 秒重建一次列表会把滚动位置和选中态冲掉，比不刷新更烦人；指纹相同还意味着可以放心用长轮询 |
| 不读没必要的盘 | 差异卡片收起时只把 `diffDirty` 标脏，点开某条变更时 `showDiff` 再补拉一次 `vcs:diff` | `wc.diff()` 会把整棵工作树读一遍（含未受控文件）算 unified diff，8 秒一次是不可接受的成本；`status` 则是 stat 快路径（mtime + size 没变就不算哈希） |
| 不打断正在做的事 | `canAutoScan()` 排除提交中、改稀疏规则中、扫描中、以及**冲突编辑器打开时**；扫描期间换了仓库 / 工作副本的结果直接丢弃 | 三栏里可能是用户手打了一半的合并结果；一个过期的扫描结果写进去会把人踢回上一个上下文 |

错误处理：自动刷新用 `unwrapMaybe(res, action, quiet=true)` 解包——认证失效仍照常退回登录页（这件事必须让人知道），其余错误静默，下一轮自己重试；手动扫描的错误仍然由 `guard` 弹提示。

### 38.3 验收

`npm run smoke:ui` 新增三条断言：`#refresh-status` 已不存在且变更列表随 `vcs:status` 变化自动出现（`0 个待提交变更` → `1 个待提交变更 @ r2`）；结果没变时再扫一次列表节点**原地不动**（`kept === true`）；自动刷新前后提示浮层一字不变。`npm run build` / `npm run typecheck` 通过。

## 39. 工作副本目录按账号隔离（2026-11-17）

### 39.1 问题

一台机器上多人轮流用同一个桌面端（共用工作站很常见）：A 用账号 A 把仓库 S 检出到 `s1`，B 用账号 B 检出到 `s2`，再切回 A，上下文条上的目录变成了 `s2`。

根因不在界面，在 `userData/settings.json` 的形状：工作副本登记是一个**机器级**的 `repoDirs`，键只有 `repoId`。两个账号共用同一份映射，而「再检出一份」总是把新目录插到首位（首项 = 最近使用），于是后登录的人一检出，前一个人的首项就被顶掉了。当时的注释还把这个行为写成了有意设计（「工作副本是这台机器上的一份拷贝，记忆跟着机器走、不跟账号走」）——这个判断错了：目录确实是机器上的，但**「哪些目录属于我」是账号的事**，混在一起还会顺带把别人的本地改动带进自己的界面。

### 39.2 做法

| 层 | 改动 | 理由 |
| --- | --- | --- |
| 存储 | `settings.json` 换成 `accounts[服务端地址][用户名].repoDirs`（嵌套两级，不拼分隔符，用户名里带 `@` 或空格也不会歧义）；`loadRepoDirs(account)` / `saveRepoDirs(account, dirs)` 显式收身份 | 同名账号在**两台服务器**上是两个人，所以地址必须参与键；没有身份时读为空、写报错——一份没有主人的目录记忆下次只会变成别人的 |
| 迁移 | 老版本那份全局 `repoDirs` 只在读到它时迁一次：归给 `target` + `username` 指向的账号（就是上次登录的那个人），然后删掉全局字段；归不出来（设置文件被手工改过）就直接丢弃 | 老数据只有一份，只能给最可能的那个主人；宁可让某人重选一次目录，也不能把上一个账号的目录塞给下一个登录的人 |
| 主进程 | 新增 `session = { target, username }`，由 `vcs:connect` / `vcs:tryResume` 用**服务端返回的** `user.username` 写入，`vcs:disconnect` / `vcs:setTarget` 清空；`vcs:repoDirs` / `vcs:verifyRepoDirs` / `vcs:saveRepoDirs` 全部改成「当前 session 的那一份」 | 身份只由主进程说了算，渲染进程只能读写自己那份，换个账号也翻不到别人的目录 |
| 界面 | 无需改协议，只把注释与文案对齐（登录后读回来的仍是 `api.loadRepoDirs()`，主进程按 session 决定读谁的） | 隔离发生在存储的键上，界面看到的永远是「我这一份」 |

权衡：同一个物理目录理论上可以被两个账号分别登记（都用「选择…」接进来）。没有禁止——两个人有意共用一份检出是合法用法；但只要不是自己登记过的，别人的目录不会**自动**出现在自己的列表里，这才是要治的那个 bug。

### 39.3 验收

- `npm run smoke:accounts`（新增，本机 Electron，未进 CI）：在临时 userData 里验 7 项——A/B 各存各读、后写入者不影响前者的首项、同名不同服务器互不可见、清空到不剩时整条账号条目消失、无身份时读空写报错、老全局 `repoDirs` 迁给上次登录的账号且迁移后字段被删除、老的单字符串值仍升级成列表。
- `npm run smoke:switch`（新增，本机 Electron + 真实 `vcs serve`）：真起服务端、建管理员 alice 与普通用户 bob、A 检出到 `s1` → 退出 → B 看到「未检出到本地」并检出到 `s2` → 切回 A 显示 `s1`、下拉只有 `s1` → 再切回 B 显示 `s2`；顺手核对 `settings.json` 里两账号的 `repoDirs` 各自只含自己的目录。
- `npm run typecheck` / `npm run build` / `npm run smoke:ui`（含既有多份工作副本、稀疏、自愈、自动刷新回归）均通过。

## 40. 左侧仓库列表按「常用」排序（2026-11-17）

### 40.1 问题

仓库一多，左侧列表就退回成「服务端返回顺序」——对成员来说是随机的：每天用的那个仓库可能排在三十个仓库的最下面，每次打开客户端都要在长列表里找一遍。名字排序也不解决问题（`arch/…` 和 `report-2026-q1` 谁常用跟字母无关）。

### 40.2 做法：衰减的使用权重

「常用」用**有效使用次数**衡量，不是历史总次数。每次使用 +1，同时把旧分数按半衰期折算，所以三个月前连用 50 次压不住上周用过的 3 次。

| 项 | 取值 | 理由 |
| --- | --- | --- |
| 计一次使用 | 在列表里**点开**某个仓库；把它**检出**到本地；已选中的那个再点一次 | 都是「我真的用了它」的显式动作。自动选中第一个仓库不算——那会让排在最上面的那个每次启动再得一分，越用越钉死在顶部 |
| 半衰期 | 14 天 | 「常用」跟着当前习惯走，两周没用权重折半 |
| 保留期 | 90 天 | 三个月没碰过直接忘掉，设置文件不攒一份履历 |
| 条数上限 | 200 | 设置文件不该因为仓库多而无上限长大；超了按权重截断 |
| 落盘 | `accounts[地址][用户名].repoUsage[repoId] = { score, last }` | 与工作副本登记一样按账号隔离——「常用」是这个人的本机偏好，不是仓库属性，也不是这台机器的公共记忆 |
| 排序 | 权重降序 → 最近使用降序 → 服务端原始顺序 | 从没用过的仓库之间不会因为一次重排互相换位，列表要稳定，只有真用过的往上浮 |

`score` 存的是**截至 `last` 那一刻**的等效次数，比较大小前先折算到此刻（`decayed()`）——读的时候算，写的时候不重复折算，避免「越读越新」。界面只拿折算好的 `weight` 排序，衰减规则只有主进程一份。

### 40.3 边界

| 情况 | 处理 |
| --- | --- |
| 设置文件被手工改过 | 归一化时丢掉负分、非数字、超长未来时间戳（改过系统时钟不能因此永远排第一）；读不到就返回空表 |
| 磁盘只读 / 写盘失败 | 只在本次会话内生效，下次启动从头记——「常用」是排序偏好，绝不能因为存不下就挡住检出与切换仓库 |
| 清空工作副本登记 | 账号条目只在 `repoDirs` 与 `repoUsage` 都没有时才收掉，不能把使用记录顺手删了 |
| 退出登录 | 内存里的 `state.repoUsage` 清空；记录留在该账号名下，下次同一个人登录再读回来 |

### 40.4 验收

- `npm run smoke:accounts` 新增两段：重复使用累加权重（`r1` 两次 > `r2` 一次且约等于 2 分）、权重按账号隔离、匿名读空、落盘字段只有 `score`/`last`、清空 `repoDirs` 不删使用记录、120 天前的记录被丢掉、负分与新时间戳被归一化。
- `npm run smoke:ui` 新增一条断言 `仓库列表按常用排序`：`{r3: 6, r2: 1.5(较新), r4: 1.5(较旧)}` 渲染成 `三,二,四,一`（`r1` 没用过，留在最后）。
- `npm run smoke`（单用户端到端）/ `npm run smoke:switch`（多账号 + 真实 `vcs serve`，顺手核对 `settings.json` 里两账号的 `repoUsage` 各自独立）/ `npm run typecheck` / `npm run build` 均通过。

## 41. 动盘操作防重与主进程不阻塞（2026-11-17）

### 41.1 问题

两个症状，同一个根源：

1. 「更新」没有防重。文件一大，点下去之后界面要过好一会儿才变，用户以为没点上，就再点一次。
2. 几个 G 的文件一提交 / 一更新，客户端会「卡一下」——拖窗口不掉帧才怪。

根因在原生层：`vcs-napi` 的每个 `wc_*` 都是**同步**的 `#[napi]` 函数，跑在 Electron 主进程的
JS 线程上。一份 3 GB 的文件，提交要算两遍摘要（扫描 + 提交前校验）、写一遍 pristine
基线；更新要把几百 MB 从 spool 铺到工作副本再重算哈希——这些全都在主线程上串行执行，
期间窗口拖不动、按钮点不动。主进程被钉住时，渲染层的反馈也是延后的，于是「点了没反应 →
再点一次」，而第二次点击正好落在同一份 `wc.db` 的写事务上。

### 41.2 做法一：原生调用全部异步

| 层 | 变化 |
| --- | --- |
| `crates/vcs-napi` | 动盘的 `#[napi]` 函数改成返回 `AsyncTask<*Task>`：参数先打包成纯数据的 `*Op` 枚举，`Task::compute` 在 libuv 线程池里跑完整逻辑，`resolve` 只把结果交回 JS 线程。结果类型不同就分四种任务（JSON 串 / 计数 / 无返回 / 带 Buffer 的三方内容），硬凑成一种会把 Buffer 编成 base64 |
| 保留同步的 | `hash_bytes_hex`（入参已在内存里）、`wc_has_conflicts`（一次 `EXISTS`，等线程池往返反而更贵）；后者只出现在提交这条串行流程里，不存在与写事务并发 |
| `desktop/src/main/wc.ts` | 所有封装返回 `Promise`；新增 `serial(dir, run)`——**同一份工作副本上的原生调用按目录排队** |
| `desktop/src/main/flow.ts` / `index.ts` | 逐处 `await`。提交前的逐文件校验**顺序**执行，不并发：libuv 线程池只有 4 个线程，同时开几个 GB 级的读盘只会互相拖慢，还会挤掉下载落盘要用的线程 |

为什么要按目录排队：同步调用时代，主线程本身就是那把锁；改成异步之后，两段代码可以同时
动同一个目录——它们会各自 `open` 一份 `wc.db`（写事务互相 `SQLITE_BUSY`），更糟的是
「更新写到一半」时被另一段读到半成品。不同目录之间互不等待。

### 41.3 做法二：界面只允许一个动盘操作

`state.committing` / `state.updating` / `state.sparse.busy` 三个散落的标记合并成 `state.job`
（`''` / `update` / `commit` / `checkout` / `revert` / `sparse`），由 `beginJob()` / `endJob()`
进出：

| 行为 | 效果 |
| --- | --- |
| 按钮禁用 + 文案换成「更新中…」 | 点下去立刻有反馈，「没点上」的错觉消失 |
| 上下文条显示「更新中…」 | 长时间操作有个常驻的进度指示，横幅会自己退场，它不会 |
| `beginJob` 拿不到锁就原地返回 | 就算绕开 `disabled` 直接调函数（键盘回车、脚本）也发不出第二个请求，并且**不弹提示**——按钮本来就是灰的，再弹一句只是噪音 |
| 其它动盘按钮一起禁用 | 更新没跑完时「提交 / 检出 / 全部还原 / 应用规则」都灰着：它们动的是同一份副本 |
| 切换仓库 / 切换工作副本 / 移出列表被拦 | 进度属于当前那份副本，换了上下文界面就自相矛盾（屏幕上 B 的列表，后台在写 A 的目录） |
| 自动刷新让路 | `canAutoScan()` 只看 `state.job`，不再逐个判断三个标记 |

### 41.4 边界

| 情况 | 处理 |
| --- | --- |
| 两个窗口 / 后台刷新同时动同一目录 | 主进程 `serial()` 兜底，排队执行；界面那把锁只是第一道 |
| 操作失败 | `finally` 里 `endJob()`，按钮一定回到可用状态；错误照旧走 `guard` 的横幅 |
| 退出登录时有操作在跑 | 直接把 `state.job` 置空：新账号进来不该继承一把「有操作在跑」的锁 |
| 大文件（> 4 MiB 行级 diff / > 8 MiB 冲突三方内容） | 沿用既有体积闸门，不因为异步而放开 |

### 41.5 验收

- `npm run smoke:bigfile` 新增 `大文件哈希期间主线程不阻塞`：哈希 256 MiB 时用 5 ms 心跳量
  **事件循环最长停顿**，判据是 `max(60ms, 哈希耗时/3)`——同步实现下停顿 ≈ 哈希耗时，这条断言
  直接钉住「又跑回主线程」。实测 184 ms 哈希 / 2 ms 停顿。
- `npm run smoke:ui` 原来那条「提交按钮有忙碌态 / 提交进行中不会重复进入」扩成
  `jobGuard`：更新中 `commit` 与 `update` 按钮都禁用、上下文条写「更新中…」、拿锁期间
  `beginJob` 返回 `false`、锁被占着时 `update()` / `commit()` 零请求零提示、`endJob()` 后
  三个入口全部恢复可用。
- `npm run smoke`（提交 / 更新 / 冲突三栏 / 还原 / 删除目录自愈等全流程）、
  `npm run smoke:switch`、`npm run smoke:accounts`、`npm run typecheck`、`npm run build` 均通过。
- 冒烟脚本里所有 `wc.*` 调用同步补了 `await`；`smoke-single-user` 的「已删除目录必须报错」
  那组探针本来就同时接受同步返回与 Promise，无需改动。

## 42. 审批历史保留与管理端查看（2026-11-19）

### 42.1 诉求与判断

用户要求：「审批历史需要保留，需要可以在管理端查看」。核对现状后确认，申请单本来就是**永久留档**的——
`registration_requests` / `repo_creation_requests` / `repo_quota_requests` 三张表只有状态流转
（`pending → approved / rejected / expired`），没有任何删除路径，`decided_at` / `decided_by` /
`decision_note` 也一直在写。真正缺的是**入口**：管理端审批台只请求 `?state=pending`，处理完的记录
在界面上等于消失了。

因此这一轮不改数据模型、不改 gRPC 契约，只补「看得到」：

| 层 | 改动 |
| --- | --- |
| 管理端页面 | 审批台顶部加「待处理 / 审批历史」分段切换；历史视图是一张合并表（注册 / 建库 / 扩容），列：类型、申请对象、结果、申请说明、提交时间、处理时间、处理人、审批意见 |
| 数据来源 | 沿用既有列表接口：历史视图按类型各取一次不带 `state` 的列表（服务端按提交时间倒序、每类上限 200 条），前端滤掉 `Pending` 后按处理时间倒序合并 |
| 筛选 | 「类型」与「结果」（已通过 / 已拒绝 / 已过期）两个下拉，纯前端过滤，切换不发请求 |
| 人名字段 | 申请单里只存 `requester_user_id` / `decided_by` 的 user_id；历史表额外拉一次 `/api/users` 建 id → 用户名映射，映射不到就退回 id |
| 回归 | `crates/vcs-server/tests/lifecycle.rs::approval_history_keeps_decided_records` 钉住「通过 / 驳回 / 过期的记录仍在列表里，且带决定人、决定时间与审批意见」；`smoke-admin.cjs` 断言历史视图存在、`?state=approved|rejected|expired` 三个接口都通 |

### 42.2 取舍

- **不新增 `/api/approvals/history` 聚合接口**。三类申请的结构差异大（注册没有仓库名、扩容要算上限），
  在服务端拼一张统一表会把展示口径写死；前端三路合并更轻，也复用了既有的状态筛选能力。
- **不做服务端分页**。沿用既有「单次上限 200 条」的口径，历史视图只是这一口径的可视化；将来要翻旧账再加游标。
- **历史不代表责任转移**。审批意见仍可为空（见 §33 的拒绝规则），表格里空值统一显示 `—`，不伪造说明。

## 43. 配额按仓库独立计量（2026-11-19）

### 43.1 问题

用户反馈：「同一个账号下创建的多个仓库容量配额成共享的了，各个仓库容量配额应该是独立的」。

根因不在配额阈值（`repos.quota_bytes` 一直是每个仓库一行的独立值），而在**用量口径**：
`ServerStore::usage()` 的 `used_bytes` / `object_count` 取的是共享 CAS 的**全库对象池**字节数
（`objects.total_stored_bytes()` / `list_hashes()`）。于是一个账号下：

- 第二个仓库一建出来就显示「已用 = 第一个仓库的全部内容」，看起来配额被共享；
- `begin_commit` 的配额闸门也拿这个数做预检，B 仓库会被 A 仓库的用量顶爆（`QUOTA_EXCEEDED`）。

### 43.2 口径

`used_bytes` 改为**本仓库所有版本可达对象（树 + 文件）去重后的磁盘占用**：

| 项 | 口径 |
| --- | --- |
| 可达集合 | 遍历该仓库 `SELECT DISTINCT root_tree FROM revisions`，树按哈希去重，收集树与文件对象 |
| 字节数 | 对象的 `stored_size`（压缩后）。批量 `IN` 查询 `objects` 表，缺行回落磁盘实测 |
| 历史 | **计入全部版本**。只算 HEAD 会让「删掉再传」变成绕过配额的橡皮筋；`Purge` + GC 真正回收后才不计入 |
| 跨仓库共享 | **本仓库引用即计入**。去重是磁盘优化，不是配额优惠：同一份内容被两个仓库引用，两边各自记账 |
| `object_count` | 同上可达集合的对象数（不再是全库对象数） |
| `logical_bytes` / `file_count` | 不变，仍是 HEAD 展开后的逻辑大小与文件数 |

### 43.3 实现与代价

- 新增 `repo_stored_usage()` / `collect_reachable()` / `sum_stored_bytes()`，`ServerStore` 里加
  `usage_cache: Mutex<BTreeMap<repo_id, (head_rev, used, count)>>`。对象内容不可变，只有「新区提交」
  （`head_rev` 变）与「GC 物理删除」会改变结果，所以用 `head_rev` 当版本号即可；`run_gc_job`
  清扫完直接整表清空（宽限期到点的清理由 GC 转正，此时 `head_rev` 不一定变）。
- 遍历代价与「历史目录节点数」同阶（内容相同的版本、内容相同的子树都只走一遍），
  首次计算后按 `head_rev` 命中缓存；旧版本里被手工删掉的树对象只跳过该分支，不让容量面板整体报错。
- 回归：`crates/vcs-server/tests/lifecycle.rs::quota_usage_is_per_repo_not_shared_across_the_same_owner`
  同时钉住三件事——空仓库用量接近 0、A 仓库写入后 B 仓库用量不涨、同一份内容推进 B 不会被 A 的用量挡住。

## 44. 仓库注销与回收站（2026-11-20）

### 44.1 诉求

仓库持有人要能自己把仓库「注销」：立刻停止使用、不再出现在列表里，但**给一次反悔机会**——
N 天内管理员可以在管理端恢复，到期后彻底删除、释放磁盘空间。管理员自己也需要同一个入口
（管理端直接注销），而不是只能停用 / 归档。

归档（`ARCHIVED`）解决不了这件事：它语义是「只读封存」，没有删除期限，也不会回收任何字节。
注销必须是独立状态。

### 44.2 状态机

```
active / disabled / archived --(DeleteRepo: owner 或 admin)--> deleted
deleted --(RestoreRepo: 仅 admin)--> 注销前的状态（prev_status）
deleted --(到期后台维护 / PurgeRepo: 仅 admin)--> 物理删除（行不存在）
```

- 新状态 `REPO_STATUS_DELETED`（`repos.status = 'deleted'`），`RepoStatus::is_deleted()`。
- `repos` 新增 `deleted_at` / `deleted_by` / `delete_reason` / `purge_after` / `prev_status` 五列。
  老库靠 `migrate_repo_recycle_bin()` 重建表补上（SQLite 改不了 CHECK 约束）。
- 初始化顺序是 schema → 迁移，而 `CREATE TABLE IF NOT EXISTS` 不会给老表补列：schema 里一旦出现
  引用新列的索引 / 触发器，老库就会卡在 `no such column` 上。所以**不要给新列直接建索引**
  （`purge_after` 就没有），并且 `apply_schema_and_migrations()` 对「缺列」这类失败做了修复重试：
  先跑迁移、再把完整 schema 跑一遍（所有语句幂等）；空库与其它错误原样报出。
- 注销后 `RepoService` 的入口（`require_repo`）直接回 `ERROR_CODE_REPO_DELETED`：
  客户端据此提示「已注销，请联系管理员恢复」，而不是把它当成「不存在」或权限问题。
- `SetRepoStatus` 拒绝把状态改成 / 改出 `deleted`，强制走 `DeleteRepo` / `RestoreRepo`，
  避免把注销当成一次普通状态切换、绕过保留期与审计。

### 44.3 保留期

- 全局设置 `repo_delete_grace_days`，默认 **30 天**，管理端回收站卡片可改（0 表示到期即删）。
- 注销那一刻把 `purge_after = now + N 天` **固化到仓库行**：之后再改全局设置，只影响
  之后注销的仓库，不会把已经在回收站里的仓库提前删掉或无限延期。
- 注销同时作废该仓库所有在途提交，并把待审批的扩容申请按「已拒绝（仓库已注销）」收口，
  审批台不会积压一批永远批不下来的单子。
- 仓库名在回收站期间仍被占用（`repos.name` 唯一）：恢复后还是同一个仓库，
  不存在「注销后别人抢注同名」的歧义；彻底删除后名字释放。

### 44.4 彻底删除与空间释放

`purge_repo_rows()` 在单事务里按外键顺序删掉 `revision_changes` / `revisions` /
`repo_members` / `purged_paths` / `retention_policies` / `quota_usage` / `upload_sessions` /
`locks` / `acl` / `repo_quota_requests` / `gc_jobs`，最后删 `repos`。
`audit_log` 与建库申请单**保留**（历史凭证不因为仓库消失而消失），申请单的 `approved_repo_id`
只是一段文本，没有外键。

删完元数据后再跑一轮 GC（`run_gc_job_with(job_id, sweep_orphan_trees = true)`）：

- `reference_map()` 重新按全库版本计算可达性，只属于这个仓库的 blob 变成孤儿，被清扫；
- 常规 GC 刻意保留 tree 对象（旧版本还能展开目录），但仓库都删了就没有「旧版本」可言。
  这一轮额外回收「引用图里一个所有者都没有」的 tree 对象；仍被其它仓库 / 版本引用的树不受影响。

自动回收挂在 `run_maintenance()` 的最前面（`purge_expired_repos()`），`vcs serve` 的维护间隔
默认 300 秒，所以到期到真正删盘最多差一个周期。管理端的「彻底删除」按钮走 `PurgeRepo`，
不等保留期，同样立即回收。

### 44.5 入口与接口

| 入口 | 动作 |
| --- | --- |
| 桌面端「设置」页底部的「危险操作」卡片（仅 owner 可见，不占页头） | `vcs:deleteRepo` → `DeleteRepo`，二次确认后从列表移除并提示恢复截止时间；**不动本地工作副本** |
| 管理端「仓库详情」→ 注销 | `POST /api/repos/:id/delete` |
| 管理端「回收站」 | `GET /api/repos/deleted`、`POST /api/repos/:id/restore`、`POST /api/repos/:id/destroy` |
| 管理端保留期 | `GET/PUT /api/repo-delete-policy` |
| CLI | `repo-delete` / `repo-restore` / `repo-purge` / `repo-deleted` / `repo-delete-policy` |

管理端「全部仓库」不再返回已注销的仓库（它们只出现在回收站），否则会让人以为还能用。
恢复回到 `prev_status`：注销前是「停用」的，恢复后仍是停用，不会被偷偷启用。

### 44.6 验收

- `crates/vcs-server/tests/lifecycle.rs`：owner 注销 → 列表消失 / 成员访问报 `RepoDeleted` → 恢复可用；
  只有 owner 或管理员能注销；保留期为 0 时维护回收元数据与对象且名字可复用；
  默认 30 天不被误删且 `purge_after` 不随设置变化；彻底删除要求「已在回收站 + 管理员」；
  注销会关闭待审批扩容。
- `crates/vcs-grpc/tests/e2e.rs::recycle_bin_rpcs_round_trip`：真实 gRPC 走完
  改保留期 → 注销 → `ListRepos` 为空 / `GetHead` 回 `REPO_DELETED` → 回收站列表 → 恢复 →
  再注销 → 彻底删除 → `GetRepo` 回 `REPO_NOT_FOUND`。
- `desktop/scripts/smoke-admin.cjs`：注销 → 回收站可见（带理由与保留天数）→「全部仓库」不含它 →
  状态接口不能绕过恢复 → 恢复回停用 → 彻底删除后回收站清空。

## 45. 下线自动清理，改为用户主动彻底删除（2026-11-24）

### 45.1 诉求

「保留策略按正则到期删数据」这套没人真敢开：规则写错一次就是不可逆的内容丢失，而实际清理需求是偶发的、点名的。
要的是相反的东西——**用户在设置页自己勾目录或文件，点一次就彻底删除**，别有任何后台替人做决定。

### 45.2 什么是「彻底删除」

| 步骤 | 行为 |
| --- | --- |
| 删除提交 | 在 HEAD 里移除选中路径（前缀匹配，选目录即整棵子树） |
| 裁剪标记 | `purged_paths` 直接写 `active`，GC 标记时跳过这些路径 |
| 当场 GC | 同步跑完一轮，只回收这些路径独占的 blob；被别处共享的照旧保留 |
| 记录 | `ListPurgedPaths` 可查，但**没有撤销入口**——内容字节已经没了 |

本地工作副本不受影响：删除只发生在服务端，用户在本地仍看得到文件，下次「更新」时按服务端删除处理（本地改过的走 delete/modify 冲突）。

### 45.3 去掉了什么

- `retention_policies` 表、4 个 RPC（`List/Upsert/DeleteRetentionPolicy`、`ApplyRetention`）、CLI `retention-*`、管理端「保留策略」卡片与「预览/执行策略」按钮；
- `PurgeRequest.immediate`（字段 `reserved 3`）：不再有「先进回收站」这条路；
- `RevertPurge` RPC、CLI `unpurge`、管理端「撤销」按钮；
- `repos.grace_days` 与 `SetRepoGraceDays`：宽限期这个概念不存在了；
- `promote_pending_purges`：没有 PENDING，就不需要转正；
- `run_maintenance` 里的保留策略执行：维护只做「回收站到期仓库 + 全库 GC」。

**保留**：仓库注销 / 回收站 / 到期物理删除（§44）是仓库级生命周期，与路径清理无关，原样不动。

### 45.4 老库迁移

`migrate_purge_immediate()`：

- `state='pending'` 的历史行收口成 `active`。转正逻辑已删，不收口的话这些路径会被 GC 永远跳过；
- `state='reverted'` 保持原样——它表示内容已恢复，GC 本来就该尊重这个标记；
- `DROP TABLE IF EXISTS retention_policies`。

### 45.5 桌面端入口

「设置」页新增「清理空间」卡片：

1. 点「选择目录或文件」懒加载 HEAD 目录树（复用 `vcs:tree`），目录与文件都可勾；
   HEAD 里看不到、但仍占着盘的历史路径**默认就在列表里**（删除线标记），不给开关：
   只删 HEAD 就是「看起来删了、磁盘没腾」，这个选择不该丢给用户；
2. 「彻底删除」二次确认（列出前 6 项），确认后走 `vcs:purge`；
   删完这些路径从列表里消失（服务端 `list_deleted_paths` 过滤 `active` 标记），不再出现「删了还在」；
3. 结果里**先给删除后的配额**：`当前已用 X / 配额上限 Y`，配额口径永远按删除后计算，
   与物理副本有没有被回收无关；若有内容仍被 `仓库:路径` 引用（`PurgeResponse.kept_by`），
   只补一句「物理副本要等最后一个引用消失才回收」，不再让用户去别的仓库找开关；
4. 成功后清空选择、重读目录树，并提示本地文件不会自动删除。

权限：读写及以上成员可执行；只读成员点预估就会被服务端拒绝（`RepoMemberForbidden`），界面不做假按钮。

### 45.5.1 两套容量口径（2026-12-02）

| 视角 | 数字 | 口径 |
| --- | --- | --- |
| 桌面端配额 / `GetQuota` | `used_bytes` | 本仓库所有版本可达对象去重字节，**跳过 active 清理前缀**：彻底删除后立刻回落，即使内容还被别的仓库引用 |
| 管理端概览「磁盘已用 / 可用 / 共」 | `storage`（`/api/overview` 新增） | 数据卷真实容量（`disk_capacity`），审批扩容时的硬约束 |
| 管理端概览「CAS 物理占用」 | `object_bytes` | 对象池里 `pending_delete = 0` 的行，跨仓库共享只算一份 |

用户要的是「删了容量就该降」，管理端要的是「这块盘还剩多少」——两个问题用两个数字回答，
不拿其中一个去冒充另一个。仓库详情的「已用」仍按本仓库计量，并在文案里注明含历史、共享内容各记一份。

### 45.6 验收

- `lifecycle.rs::immediate_purge_reclaims_only_uniquely_owned_content`：删除后 HEAD 不含目标路径、独占内容物理消失、共享内容保留、记录即 `active`；
- `lifecycle.rs::purged_content_reports_content_purged_instead_of_missing`：旧版本读被清理的路径回 `CONTENT_PURGED`；
- `lifecycle.rs::purge_releases_usage_even_when_content_is_shared`：内容被别的仓库共享时，
  对象仍在盘上，但本仓库的用量必须立刻回落（统计口径与 GC 标记口径一致）；
- `smoke-single-user.cjs`：预估 → 彻底删除 → GC 完成 → 配额回落（不再有回收站与撤销段）；
- `lifecycle.rs::deleted_paths_are_listed_and_can_be_released_from_history`：普通删除后 GC 不回收、
  容量仍计；`list_deleted_paths` 列出 `old`；从历史彻底删除不产生新版本、内容被回收、容量回落；
  删除后列表必须为空；HEAD 与历史都没有的路径被拒绝；
- `lifecycle.rs::reusing_a_purged_path_does_not_get_its_content_swept`：清理过的路径重新提交后，
  新内容不能被旧标记连坐（否则 GC 会删掉刚提交的 blob）；
- `lifecycle.rs::repeated_purge_of_the_same_path_does_not_duplicate_markers`：连点两次只留一条标记；
- `smoke-single-user.cjs`：写入 3 MiB → 提交 → 普通删除后容量不变 → 从历史彻底删除后降到几百字节；
- `smoke-ui.cjs`：设置页勾选 `docs/` + `README.md` → 摘要「已选 2 项」→ 直接删除 → 提交的路径被规范化成
  `README.md,docs` → 结果里给出删除后的「当前已用 / 配额上限」、摘要清空；历史路径默认带删除线出现，
  删完从列表消失（`historyAfter` 为空）；
- `smoke-admin.cjs`：`/api/overview` 必须带出数据卷真实容量（`storage.total_bytes > 0`）。

---

## 46. 帮助菜单与客户端版本分发（2026-12-02）

这一轮解决两个「装上之后怎么用 / 怎么升级」的问题：客户端里没有任何说明书，
升级只能靠人手动找安装包。两件事都收在既有边界里——帮助是纯前端页面，
版本分发是服务端存储 + gRPC 流式下发，不引入 HTTP 下载地址、不新增进程。

### 46.1 帮助：一个菜单，一份说明书

- **应用菜单**（`BuildMenu`）新增「帮助 → 使用帮助（F1）/ 检查更新… / 关于 svn-next」。
  自建菜单时保留「编辑」「视图」两组 role：macOS 上 `Cmd+C` / 缩放依赖菜单 role 才生效，
  删掉等于把输入框废掉。
- **界面入口**：左下角 footer 的「帮助」（与「意见反馈」同处一行工具条）。菜单与按钮都调用同一个 `openHelp()`，
  帮助页记住「从哪个视图进来」，返回时回到原处（工作副本不会被切掉）。
- **内容组织**：14 节按界面使用顺序排列（登录 → 仓库列表 → 检出 → 稀疏 → 变更/差异/冲突 →
  提交 → 更新/还原 → 历史 → 容量 → 清理 → 成员 → 注销 → 版本与更新 → 常见问题），
  左侧目录锚点跳转。帮助页只讲客户端能做的事，治理类操作明确指回 Web 管理端。
- 未登录时点菜单「使用帮助」不硬跳：登录页没有主界面，只提示「登录后可查看」。

### 46.2 版本分发：上传即推送，客户端自己来问

| 决策 | 做法 | 理由 |
| --- | --- | --- |
| 走哪条链路 | 新增 `ClientUpdateService`（`CheckClientUpdate` + `DownloadClientRelease` 服务端流），**不走 HTTP** | 桌面端只认识 gRPC 地址；管理端 HTTP 地址客户端看不到，也可能不可达。开一条公网下载 URL 等于多一套鉴权与部署假设 |
| 推送判定 | 同平台里**版本号最高且未撤回**的那份 | 不需要「设为最新」开关；撤回自动回落，状态永远只有一处真源。`(platform, version)` 唯一约束防止「装的是哪一份」说不清 |
| 鉴权 | 两个 RPC 免认证 | 登录页也要能提示升级；安装包是全员分发物，不含仓库数据。管理端上传 / 撤回仍在 HTTP 管理端，走管理员门 |
| 上传 | `POST /api/client-releases`（multipart），流式写暂存目录 → 落盘算 blake3 → 移进 `<release_id>/` → 写库 | 安装包上百 MiB，全程不进内存；登记失败顺手清掉暂存文件 |
| 下载 | 1 MiB 分块流式下发，客户端边收边写 `.part` | 与 `ObjectStream` 对称：内存只压一片，包多大都不受 gRPC 消息上限约束 |
| 校验 | 下载完用 `wc.hashFile`（blake3）比对 `content_hash`，不一致删文件并报错 | 半截或拼错的包绝不能交给安装程序 |
| 触发时机 | 登录 / 恢复会话后一次、登录页一次、每 6 小时一次、菜单手动一次 | 客户端常常开一整天，只查启动那一次会让当天下午推的版本等到第二天 |
| 打扰程度 | 弹窗一次（同一版本点「稍后提醒」后不再自动弹），下载与安装必须用户确认 | 「推送」是通知，不是静默替换正在运行的程序 |

服务端只存元数据 + 文件（`<store>/client-releases/<release_id>/<file_name>`），
用量不占仓库配额；中断的上传在下次启动时按 mtime 清理（只清一小时以前，
避免 `vcs server info` 这类并发进程误删正在上传的暂存文件）。

版本比较规则只有一处真源（`vcs_server::compare_versions`）：按 `.` 拆数字段逐段比、
缺段当 0、`-` 之后是预发布标识（`0.2.0-beta.1` < `0.2.0`）。客户端不重复实现判定，
只负责把 `app.getVersion()` 报上去。

### 46.3 验收

- `vcs-server` 单测：`versions_compare_by_numeric_segments` / `prerelease_sorts_before_final` /
  `version_validation_rejects_noise` / `file_names_are_reduced_to_a_basename` / `platform_accepts_only_known_values`；
- `e2e.rs::client_release_is_pushed_and_streams_back`：上传 2.5 MiB 安装包 → 旧版本收到推送、
  同版本不再推送、其他平台无推送 → 分块序号连续且 `last` 收尾、拼起来与原文件逐字节相同 →
  撤回后不再推送但仍可下载；
- `smoke-admin.cjs`：页面有客户端版本页与上传表单 → 初始为空 → multipart 上传（哈希 / 大小正确）→
  重复版本 400 → 推送指向新版本 → 撤回后回落为空 → 删除后清空 → 未登录 401；
- `smoke-ui.cjs`：帮助页目录 14 项与 14 个分节一一对应、版本卡片在位；更新弹窗能开、能关，
  「稍后提醒」记住当前版本；
- 手工：`vcs serve` + 上传 3 MB 安装包 → 客户端 `checkClientUpdate('darwin','0.1.0')` 命中 0.2.0 →
  流式下载进度到 100% → blake3 与服务端 `content_hash` 一致。

---

## 47. 客户端意见反馈（2026-12-02）

桌面端要有一个「说问题」的地方。做成工单系统太重（状态机、通知、SLA 全都要维护），
做成一句「有问题发邮件」又没人知道发给谁。所以只做一张单据：**提交 → 管理端看 → 点掉**。

### 47.1 链路

| 环节 | 做法 | 理由 |
| --- | --- | --- |
| 入口 | 左下角 footer 的「意见反馈」、帮助页右上角按钮、菜单「帮助 → 意见反馈…」，同一个弹窗 | 三处入口覆盖「随手提」「边看说明边提」「键盘用户」；不占 tab、不打断当前工作副本 |
| 提交 | `ClientFeedbackService.SubmitFeedback`（gRPC，**需要登录**） | 服务端要记「谁提的」，才回得了信；也顺手挡住了匿名刷屏 |
| 元信息 | 版本号 / 平台由主进程补齐，账号由 token 决定 | 界面填不了、也填不错；用户不需要知道自己在哪个平台 |
| 查看 | `GET /api/client-feedback?handled=pending\|handled\|all` | 管理端只读列表，默认只看待处理 |
| 处理 | `POST /api/client-feedback/:id/handled`、`DELETE /api/client-feedback/:id` | 「标记已处理」= 勾掉待办，误点可重新打开；确认无用再删 |

### 47.2 数据与展示

`client_feedback` 一张表：`user_id` 用于追溯，`username` / `display_name` 存**提交时的快照**——
账号后来改名或被停用，「当时是谁提的」仍然看得到。`handled_by` 落库存 user_id（与审计一致），
读取时用子查询换成用户名（`COALESCE` 找不到再退回 id），管理端不该对着 `u_xxx` 猜是谁处理的。

正文按纯文本渲染（`white-space: pre-wrap` + `word-break`），不解析 Markdown：反馈里出现
`<script>` 或奇怪缩进时，最安全的做法就是原样显示。字数上限 4000 字，联系方式 200 字，
类型只接受 `bug` / `idea` / `other`。

**5 秒节流**：同一账号 5 秒内只收一条。它同时挡住了连点、网络重试和最简单的脚本刷屏，
且正常手速不会触发；被拒时返回 `INVALID_ARGUMENT` + 可读原因。

### 47.3 刻意不做的

- 不做「已回复」状态与站内通知：没有可靠的通知渠道（客户端不常驻），半套通知比没有更糟；
- 不做附件上传：反馈里贴日志的需求可以用联系方式解决，附件会引入另一套存储与清理；
- 不在桌面端展示「我的反馈」历史：反馈是单向的，管理端处理完也不会回写状态。

### 47.4 验收

- `lifecycle.rs::client_feedback_is_recorded_with_snapshot_and_handled_by_admin`：提交保存快照、
  普通用户读列表被拒、管理员可标记 / 重新统计 / 删除；
- `lifecycle.rs::client_feedback_rejects_bad_input_and_flooding`：未知类型、空内容、超长、
  5 秒内第二条全部拒绝；
- `e2e.rs::client_feedback_requires_login_and_reaches_admin_view`：没带 token 是 `UNAUTHENTICATED`、
  正常提交返回 id、未知类型是业务错误、管理端视角能看到提交人与内容；
- `smoke-admin.cjs`：概览带 `pending_feedback`；列表初始为空、未登录 401；用桌面端编译好的
  gRPC 客户端真提交一条 → 待处理 1 条 → 标记已处理 → 待处理 0 / 已处理 1 → 删除后清空
  （缺 `desktop/dist` 时跳过数据链路，路由与鉴权照测）；
- `smoke-ui.cjs`：弹窗能开、正常提交后关闭并清空、提示「反馈已提交」，内容过短被拦下且弹窗不关。

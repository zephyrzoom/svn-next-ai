//! gRPC 层的端到端测试：**真的起一个服务、真的走 TCP**。
//!
//! 只测 handler 逻辑没有意义——这一层唯一的价值就是「把 ServerStore 正确地暴露到网络上」，
//! 所以这里用内核分配的端口起真实服务，再用生成的客户端桩把一条完整链路跑一遍：
//! 登录 → 建库 → 两阶段提交 → 读日志/树/配额 → 清理与 GC → 审批。
//!
//! 重点验证四件事：
//!   1. 凭证从 metadata 走通，且没带凭证时是 `UNAUTHENTICATED`；
//!   2. 业务错误以响应内 `Status` + 正确的 `ErrorCode` 返回（不是 gRPC 错误串）；
//!   3. 两阶段提交的三段（Begin / Push 流 / Finalize）能跨网络拼起来；
//!   4. 成员门在网络上依然生效。

use std::sync::{Arc, Mutex};

use tonic::transport::Channel;
use tonic::Request;
use vcs_core::{hash_bytes, ChangeKind};
use vcs_grpc::{serve_in_background, Store};
use vcs_proto::vcs::repo::v1 as pb;
use vcs_proto::vcs::repo::v1::auth_service_client::AuthServiceClient;
use vcs_proto::vcs::repo::v1::repo_admin_service_client::RepoAdminServiceClient;
use vcs_proto::vcs::repo::v1::repo_service_client::RepoServiceClient;
use vcs_server::ServerStore;

const PASSWORD: &str = "Abcdef1!";
/// 与 `vcs_core::REPO_QUOTA_EXPANSION_STEP_BYTES` 对齐：一次扩容固定 10 GiB。
const EXPANSION_STEP: u64 = 10 * 1024 * 1024 * 1024;

struct Harness {
    root: std::path::PathBuf,
    addr: std::net::SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    /// 与线上服务共用同一份存储：版本分发的用例要直接往库里塞安装包。
    store: Store,
}

impl Harness {
    async fn start(tag: &str) -> Self {
        Self::start_inner(tag, true).await
    }

    /// 空库启动：用来验证「第一个注册 / 第一个 LDAP 登录自动成为管理员」的引导链路。
    async fn start_empty(tag: &str) -> Self {
        Self::start_inner(tag, false).await
    }

    async fn start_inner(tag: &str, with_admin: bool) -> Self {
        let root = std::env::temp_dir().join(format!(
            "vcs-grpc-{tag}-{}-{}",
            std::process::id(),
            vcs_core::auth::random_token(4)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let store = ServerStore::open(root.join("store")).unwrap();
        // 服务端进程里通常由部署脚本做这一步；测试里直接建管理员。
        if with_admin {
            store.bootstrap_admin("alice", "张爱丽", PASSWORD).unwrap();
        }
        let store: Store = Arc::new(Mutex::new(store));
        let (addr, shutdown, _handle) = serve_in_background(store.clone()).await.unwrap();
        Self {
            root,
            addr,
            shutdown: Some(shutdown),
            store,
        }
    }

    async fn channel(&self) -> Channel {
        Channel::from_shared(format!("http://{}", self.addr))
            .unwrap()
            .connect()
            .await
            .unwrap()
    }

    async fn auth(&self) -> AuthServiceClient<Channel> {
        AuthServiceClient::new(self.channel().await)
    }

    async fn repos(&self) -> RepoServiceClient<Channel> {
        RepoServiceClient::new(self.channel().await)
    }

    async fn admin(&self) -> RepoAdminServiceClient<Channel> {
        RepoAdminServiceClient::new(self.channel().await)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn bearer<T>(mut req: Request<T>, token: &str) -> Request<T> {
    req.metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    req
}

async fn login(h: &Harness, username: &str, password: &str) -> String {
    let resp = h
        .auth()
        .await
        .login(Request::new(pb::LoginRequest {
            username: username.into(),
            password: password.into(),
            source: pb::AuthSource::Local as i32,
            remember_me: false,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.status.unwrap().code, pb::ErrorCode::Ok as i32);
    resp.access_token
}

#[tokio::test]
async fn login_requires_credentials_and_maps_business_errors() {
    let h = Harness::start("login").await;

    // 没带凭证访问需要鉴权的接口：必须是传输层 UNAUTHENTICATED，客户端据此跳登录页。
    let err = h
        .repos()
        .await
        .get_head(Request::new(pb::GetHeadRequest {
            repo_id: "repo_x".into(),
        }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unauthenticated);

    // 密码错属于业务错误：正常返回 200，错误码在 Status 里。
    let resp = h
        .auth()
        .await
        .login(Request::new(pb::LoginRequest {
            username: "alice".into(),
            password: "wrong".into(),
            source: pb::AuthSource::Local as i32,
            remember_me: false,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        resp.status.unwrap().code,
        pb::ErrorCode::InvalidCredentials as i32,
        "错误码必须整体对齐 proto，不能因为 Rust 枚举从 0 开始就错一位"
    );

    // 令牌有效时 WhoAmI 能报出身份。
    let token = login(&h, "alice", PASSWORD).await;
    let me = h
        .auth()
        .await
        .who_am_i(bearer(Request::new(pb::WhoAmIRequest {}), &token))
        .await
        .unwrap()
        .into_inner();
    let me = me.user.unwrap();
    assert_eq!(me.username, "alice");
    assert_eq!(
        me.display_name, "张爱丽",
        "WhoAmI 必须返回姓名：免登录恢复时右上角才不会退回显示账号"
    );
}

#[tokio::test]
async fn remember_me_signs_a_30_day_session() {
    let h = Harness::start("remember-me").await;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    // remember_me=false：12 小时，CLI / Web 管理端 / 公共机器保持原来的安全边界。
    let short = h
        .auth()
        .await
        .login(Request::new(pb::LoginRequest {
            username: "alice".into(),
            password: PASSWORD.into(),
            source: pb::AuthSource::Local as i32,
            remember_me: false,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(short.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert!(
        (short.expires_at - now - vcs_core::auth::DEFAULT_TOKEN_TTL_SECONDS).abs() < 30,
        "默认会话应为 12 小时，实际 {}",
        short.expires_at - now
    );

    // remember_me=true（桌面端默认）：30 天，且这张 token 立刻可用（不是仅仅把数字写大）。
    let long = h
        .auth()
        .await
        .login(Request::new(pb::LoginRequest {
            username: "alice".into(),
            password: PASSWORD.into(),
            source: pb::AuthSource::Local as i32,
            remember_me: true,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(long.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert!(
        (long.expires_at - now - vcs_core::auth::REMEMBER_ME_TTL_SECONDS).abs() < 30,
        "免登录会话应为 30 天，实际 {}",
        long.expires_at - now
    );
    assert_eq!(
        long.user.as_ref().unwrap().display_name,
        "张爱丽",
        "Login 响应要带姓名"
    );
    // 30 天 token 恢复会话走 WhoAmI，姓名必须和刚登录时一致。
    let me = h
        .auth()
        .await
        .who_am_i(bearer(
            Request::new(pb::WhoAmIRequest {}),
            &long.access_token,
        ))
        .await
        .unwrap()
        .into_inner();
    let me = me.user.unwrap();
    assert_eq!(me.username, "alice");
    assert_eq!(me.display_name, "张爱丽");
}

#[tokio::test]
async fn full_commit_round_trip_over_the_wire() {
    let h = Harness::start("commit").await;
    let token = login(&h, "alice", PASSWORD).await;

    // 建库（管理员直通）
    let repo = h
        .admin()
        .await
        .create_repo_direct(bearer(
            Request::new(pb::CreateRepoDirectRequest {
                repo_name: "reports".into(),
                repo_id_hint: String::new(),
                quota_bytes: 20 * 1024 * 1024,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(repo.status.unwrap().code, pb::ErrorCode::Ok as i32);
    let repo_id = repo.repo.unwrap().repo_id;

    // 两阶段提交：Begin 声明一个新增文件
    let content = b"october summary\n";
    let hash = hash_bytes(content);
    let begin = h
        .repos()
        .await
        .begin_commit(bearer(
            Request::new(pb::BeginCommitRequest {
                repo_id: repo_id.clone(),
                base_rev: 0,
                changes: vec![pb::Change {
                    kind: pb::ChangeKind::Add as i32,
                    path: "202610/summary.txt".into(),
                    old_hash: String::new(),
                    new_hash: vcs_core::to_hex(&hash),
                    from_path: String::new(),
                    props: Vec::new(),
                }],
                message: "首次提交".into(),
                estimated_new_bytes: content.len() as u64,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(begin.status.unwrap().code, pb::ErrorCode::Ok as i32);
    // 服务端还没有这个对象，必须让客户端推上来。
    assert_eq!(begin.missing_hashes, vec![vcs_core::to_hex(&hash)]);
    let session_id = begin.session_id;

    // Push 是客户端流：一批一条。
    let batch = pb::ObjectBatch {
        session_id: session_id.clone(),
        objects: vec![pb::Object {
            hash: vcs_core::to_hex(&hash),
            kind: pb::ObjectKind::Blob as i32,
            data: content.to_vec(),
            compressed: false,
        }],
        chunks: Vec::new(),
    };
    let ack = h
        .repos()
        .await
        .push_objects(bearer(
            Request::new(tokio_stream::iter(vec![batch])),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ack.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(ack.received_objects, 1);
    assert_eq!(ack.received_bytes, content.len() as u64);

    // Finalize 分配版本号
    let finalize = h
        .repos()
        .await
        .finalize_commit(bearer(
            Request::new(pb::FinalizeCommitRequest {
                session_id: session_id.clone(),
                message: "首次提交".into(),
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(finalize.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(finalize.rev, 1);
    assert!(
        !finalize.root_tree.is_empty(),
        "响应必须带 root_tree 供客户端校验"
    );

    // 读侧：head / tree / log / 配额
    let head = h
        .repos()
        .await
        .get_head(bearer(
            Request::new(pb::GetHeadRequest {
                repo_id: repo_id.clone(),
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(head.rev, 1);

    let tree = h
        .repos()
        .await
        .get_tree(bearer(
            Request::new(pb::GetTreeRequest {
                repo_id: repo_id.clone(),
                rev: 0,
                paths: Vec::new(),
                depth: pb::Depth::Infinity as i32,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(tree.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(tree.entries.len(), 1);
    assert_eq!(tree.entries[0].name, "202610/summary.txt");

    let log = h
        .repos()
        .await
        .get_log(bearer(
            Request::new(pb::GetLogRequest {
                repo_id: repo_id.clone(),
                from_rev: 0,
                to_rev: 0,
                path_prefix: String::new(),
                limit: 10,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(log.revisions.len(), 2, "r0 与 r1");
    assert_eq!(log.revisions[0].rev, 1);
    assert_eq!(log.revisions[0].message, "首次提交");

    let quota = h
        .repos()
        .await
        .get_quota(bearer(
            Request::new(pb::GetQuotaRequest {
                repo_id: repo_id.clone(),
                path_prefix: String::new(),
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(quota.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert!(quota.used_bytes > 0);
    assert_eq!(
        quota.effective.unwrap().source,
        pb::QuotaSource::RepoOverride as i32
    );

    // Checkout 是服务端流：把所有 blob 打回来
    let mut stream = h
        .repos()
        .await
        .checkout(bearer(
            Request::new(pb::CheckoutRequest {
                repo_id: repo_id.clone(),
                rev: 0,
                paths: Vec::new(),
                depth: pb::Depth::Infinity as i32,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    let first = tokio_stream::StreamExt::next(&mut stream)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.objects.len(), 1);
    assert_eq!(first.objects[0].data, content);

    // 稀疏路径：Checkout 流与 GetTree 都按前缀过滤，规则外的文件一个对象都不下发。
    let mut sparse_stream = h
        .repos()
        .await
        .checkout(bearer(
            Request::new(pb::CheckoutRequest {
                repo_id: repo_id.clone(),
                rev: 0,
                paths: vec!["docs".into()],
                depth: pb::Depth::Infinity as i32,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    let mut sparse_objects = 0usize;
    while let Some(batch) = tokio_stream::StreamExt::next(&mut sparse_stream).await {
        sparse_objects += batch.unwrap().objects.len();
    }
    assert_eq!(sparse_objects, 0);

    let sparse_tree = h
        .repos()
        .await
        .get_tree(bearer(
            Request::new(pb::GetTreeRequest {
                repo_id: repo_id.clone(),
                rev: 0,
                paths: vec!["202610".into()],
                depth: pb::Depth::Infinity as i32,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(sparse_tree.entries.len(), 1);
    assert_eq!(sparse_tree.entries[0].name, "202610/summary.txt");
}

#[tokio::test]
async fn out_of_date_and_membership_are_reported_in_status() {
    let h = Harness::start("guard").await;
    let token = login(&h, "alice", PASSWORD).await;

    let repo = h
        .admin()
        .await
        .create_repo_direct(bearer(
            Request::new(pb::CreateRepoDirectRequest {
                repo_name: "guard".into(),
                repo_id_hint: String::new(),
                quota_bytes: 0,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner()
        .repo
        .unwrap();

    // 基于一个不存在的版本号提交：必须是 OUT_OF_DATE，客户端据此提示先 update。
    let resp = h
        .repos()
        .await
        .begin_commit(bearer(
            Request::new(pb::BeginCommitRequest {
                repo_id: repo.repo_id.clone(),
                base_rev: 99,
                changes: vec![pb::Change {
                    kind: pb::ChangeKind::Add as i32,
                    path: "a.txt".into(),
                    old_hash: String::new(),
                    new_hash: vcs_core::to_hex(&hash_bytes(b"a")),
                    from_path: String::new(),
                    props: Vec::new(),
                }],
                message: "过期提交".into(),
                estimated_new_bytes: 1,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.status.unwrap().code, pb::ErrorCode::OutOfDate as i32);

    // 造一个非成员用户（管理员直接建号，绕过注册流程）
    {
        let store = ServerStore::open(h.root.join("store")).unwrap();
        let session = store.authenticate(&token).unwrap();
        store
            .create_user(&session, "bob", "李波", PASSWORD, vcs_core::Role::User)
            .unwrap();
    }
    let bob = login(&h, "bob", PASSWORD).await;
    let resp = h
        .repos()
        .await
        .get_head(bearer(
            Request::new(pb::GetHeadRequest {
                repo_id: repo.repo_id.clone(),
            }),
            &bob,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        resp.status.unwrap().code,
        pb::ErrorCode::RepoNotMember as i32,
        "成员门必须在网络层同样生效"
    );

    // 成员管理：owner 加人之后就能读
    let users = h
        .admin()
        .await
        .search_users(bearer(
            Request::new(pb::SearchUsersRequest {
                query: "bob".into(),
                limit: 10,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(users.users.len(), 1);
    let bob_id = users.users[0].user_id.clone();
    let added = h
        .admin()
        .await
        .add_member(bearer(
            Request::new(pb::AddMemberRequest {
                repo_id: repo.repo_id.clone(),
                user_id: bob_id,
                role: pb::RepoMemberRole::Writer as i32,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(added.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(
        added.member.unwrap().role,
        pb::RepoMemberRole::Writer as i32
    );

    let resp = h
        .repos()
        .await
        .get_head(bearer(
            Request::new(pb::GetHeadRequest {
                repo_id: repo.repo_id.clone(),
            }),
            &bob,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.status.unwrap().code, pb::ErrorCode::Ok as i32);

    // ListRepos 只返回自己参与的仓库：bob 现在能看到，admin 也能。
    let bob_list = h
        .admin()
        .await
        .list_repos(bearer(
            Request::new(pb::ListReposRequest {
                filter: pb::RepoStatus::Active as i32,
            }),
            &bob,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(bob_list.repos.len(), 1);
}

#[tokio::test]
async fn admin_approval_and_purge_over_grpc() {
    let h = Harness::start("admin").await;
    let token = login(&h, "alice", PASSWORD).await;

    // 注册（自带密码）→ 审批 → 直接登录，全走网络接口
    let reg = h
        .auth()
        .await
        .register(Request::new(pb::RegisterRequest {
            username: "carol".into(),
            display_name: "王佳".into(),
            reason: "归档".into(),
            password: PASSWORD.into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reg.status.unwrap().code, pb::ErrorCode::Ok as i32);
    // 未审批前密码不管用。
    let early = h
        .auth()
        .await
        .login(Request::new(pb::LoginRequest {
            username: "carol".into(),
            password: PASSWORD.into(),
            source: pb::AuthSource::Local as i32,
            remember_me: false,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        early.status.unwrap().code,
        pb::ErrorCode::AccountPending as i32
    );

    // 弱密码必须在注册这一步就被服务端拒绝。
    let weak = h
        .auth()
        .await
        .register(Request::new(pb::RegisterRequest {
            username: "carol2".into(),
            display_name: "王佳2".into(),
            reason: "归档".into(),
            password: "short".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        weak.status.unwrap().code,
        pb::ErrorCode::PasswordPolicyViolation as i32
    );

    let approved = h
        .auth()
        .await
        .approve_registration(bearer(
            Request::new(pb::ApproveRegistrationRequest {
                request_id: reg.request_id.clone(),
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(approved.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert!(!approved.user_id.is_empty());
    // 审批后直接能用注册时的密码登录，服务端不再下发任何凭证。
    let carol = login(&h, "carol", PASSWORD).await;

    // 仓库申请 → 审批 → 清理闭环。申请由 carol 本人提交，审批后她就是 owner。
    let req = h
        .admin()
        .await
        .request_repo(bearer(
            Request::new(pb::RequestRepoRequest {
                repo_name: "carol-repo".into(),
                repo_id_hint: String::new(),
                reason: "个人归档".into(),
            }),
            &carol,
        ))
        .await
        .unwrap()
        .into_inner();
    let repo = h
        .admin()
        .await
        .approve_repo_creation(bearer(
            Request::new(pb::ApproveRepoCreationRequest {
                request_id: req.request_id,
                decision_note: "同意".into(),
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(repo.status.unwrap().code, pb::ErrorCode::Ok as i32);
    let repo_id = repo.repo.unwrap().repo_id;

    // 扩容申请：容量不填，服务端固定 +10 GiB，由管理员按磁盘余量审批。
    let expansion = h
        .admin()
        .await
        .request_repo_expansion(bearer(
            Request::new(pb::RequestRepoExpansionRequest {
                repo_id: repo_id.clone(),
                reason: "素材变多".into(),
            }),
            &carol,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        expansion.status.unwrap().code,
        pb::ErrorCode::Ok as i32,
        "扩容申请应被接受"
    );

    let mine = h
        .admin()
        .await
        .list_repo_quota_requests(bearer(
            Request::new(pb::ListRepoQuotaRequestsRequest {
                filter: pb::RepoCreationStatus::Pending as i32,
                limit: 10,
            }),
            &carol,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(mine.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(mine.requests.len(), 1);
    let pending = &mine.requests[0];
    assert_eq!(pending.increment_bytes, EXPANSION_STEP);
    assert_eq!(
        pending.target_quota_bytes,
        pending.quota_before_bytes + EXPANSION_STEP
    );

    // 磁盘容量是宿主机信息：普通用户看不到，管理员能看到。
    let denied = h
        .admin()
        .await
        .get_storage_capacity(bearer(
            Request::new(pb::GetStorageCapacityRequest {}),
            &carol,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        denied.status.unwrap().code,
        pb::ErrorCode::PermissionDenied as i32
    );

    let capacity = h
        .admin()
        .await
        .get_storage_capacity(bearer(
            Request::new(pb::GetStorageCapacityRequest {}),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(capacity.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert!(capacity.capacity.unwrap().total_bytes > 0);

    let approved_expansion = h
        .admin()
        .await
        .approve_repo_quota_request(bearer(
            Request::new(pb::ApproveRepoQuotaRequestRequest {
                request_id: pending.request_id.clone(),
                decision_note: "同意".into(),
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        approved_expansion.status.unwrap().code,
        pb::ErrorCode::Ok as i32
    );
    assert_eq!(
        approved_expansion.quota_bytes,
        pending.quota_before_bytes + EXPANSION_STEP
    );

    let estimate = h
        .repos()
        .await
        .estimate_purge(bearer(
            Request::new(pb::EstimatePurgeRequest {
                repo_id: repo_id.clone(),
                paths: vec!["202610".into()],
            }),
            &carol,
        ))
        .await
        .unwrap()
        .into_inner();
    // 空仓库里没有这个目录：dry-run 仍应成功返回（0 字节），而不是报错。
    assert_eq!(estimate.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(estimate.reclaimable_bytes, 0);

    // 尚未实现的方法明确返回 UNIMPLEMENTED，而不是悄悄成功。
    let err = h
        .repos()
        .await
        .lock(bearer(
            Request::new(pb::LockRequest {
                repo_id,
                paths: vec!["a.txt".into()],
                lease_seconds: 60,
            }),
            &token,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unimplemented);

    // ChangeKind 常量与服务器实现无关，但这里顺手钉住导入没被优化掉。
    let _ = ChangeKind::Add;
}

#[tokio::test]
async fn member_and_repo_admin_rpcs_work_over_the_wire() {
    let h = Harness::start("admin2").await;
    let alice = login(&h, "alice", PASSWORD).await;

    // 走完整注册流程造一个真实用户（没有「直接建号」的 RPC，管理员建号只在 CLI 侧）
    let reg = h
        .auth()
        .await
        .register(Request::new(pb::RegisterRequest {
            username: "dave".into(),
            display_name: "赵大".into(),
            reason: "协作".into(),
            password: PASSWORD.into(),
        }))
        .await
        .unwrap()
        .into_inner();
    let approved = h
        .auth()
        .await
        .approve_registration(bearer(
            Request::new(pb::ApproveRegistrationRequest {
                request_id: reg.request_id,
            }),
            &alice,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(approved.status.unwrap().code, pb::ErrorCode::Ok as i32);
    let dave = login(&h, "dave", PASSWORD).await;

    let repo = h
        .admin()
        .await
        .create_repo_direct(bearer(
            Request::new(pb::CreateRepoDirectRequest {
                repo_name: "team".into(),
                repo_id_hint: String::new(),
                quota_bytes: 0,
            }),
            &alice,
        ))
        .await
        .unwrap()
        .into_inner()
        .repo
        .unwrap();
    let repo_id = repo.repo_id;

    let dave_id = h
        .admin()
        .await
        .search_users(bearer(
            Request::new(pb::SearchUsersRequest {
                query: "dave".into(),
                limit: 10,
            }),
            &alice,
        ))
        .await
        .unwrap()
        .into_inner()
        .users[0]
        .user_id
        .clone();

    // 加成员 → 改角色 → 移除，三步都从网络接口走
    let added = h
        .admin()
        .await
        .add_member(bearer(
            Request::new(pb::AddMemberRequest {
                repo_id: repo_id.clone(),
                user_id: dave_id.clone(),
                role: pb::RepoMemberRole::Writer as i32,
            }),
            &alice,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(added.status.unwrap().code, pb::ErrorCode::Ok as i32);

    let changed = h
        .admin()
        .await
        .set_member_role(bearer(
            Request::new(pb::SetMemberRoleRequest {
                repo_id: repo_id.clone(),
                user_id: dave_id.clone(),
                role: pb::RepoMemberRole::Reader as i32,
            }),
            &alice,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(changed.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(
        changed.member.unwrap().role,
        pb::RepoMemberRole::Reader as i32
    );

    let removed = h
        .admin()
        .await
        .remove_member(bearer(
            Request::new(pb::RemoveMemberRequest {
                repo_id: repo_id.clone(),
                user_id: dave_id.clone(),
            }),
            &alice,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(removed.status.unwrap().code, pb::ErrorCode::Ok as i32);

    // 被移除后立刻失去访问权
    let head = h
        .repos()
        .await
        .get_head(bearer(
            Request::new(pb::GetHeadRequest {
                repo_id: repo_id.clone(),
            }),
            &dave,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        head.status.unwrap().code,
        pb::ErrorCode::RepoNotMember as i32
    );

    // 配额覆盖：设置 → 读取 → 恢复继承
    let quota = h
        .admin()
        .await
        .set_repo_quota(bearer(
            Request::new(pb::SetRepoQuotaRequest {
                repo_id: repo_id.clone(),
                bytes: 1024 * 1024,
                inherit: false,
            }),
            &alice,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(quota.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(
        quota.effective.unwrap().source,
        pb::QuotaSource::RepoOverride as i32
    );
    let read_back = h
        .admin()
        .await
        .get_repo_quota(bearer(
            Request::new(pb::GetRepoQuotaRequest {
                repo_id: repo_id.clone(),
            }),
            &alice,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read_back.repo_bytes, 1024 * 1024);

    // 禁用仓库：读写立即被拒
    let disabled = h
        .admin()
        .await
        .set_repo_status(bearer(
            Request::new(pb::SetRepoStatusRequest {
                repo_id: repo_id.clone(),
                status: pb::RepoStatus::Disabled as i32,
            }),
            &alice,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(disabled.status.unwrap().code, pb::ErrorCode::Ok as i32);
    let blocked = h
        .repos()
        .await
        .get_head(bearer(
            Request::new(pb::GetHeadRequest {
                repo_id: repo_id.clone(),
            }),
            &alice,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        blocked.status.unwrap().code,
        pb::ErrorCode::RepoDisabled as i32
    );

    // 恢复 active 后可继续访问
    h.admin()
        .await
        .set_repo_status(bearer(
            Request::new(pb::SetRepoStatusRequest {
                repo_id: repo_id.clone(),
                status: pb::RepoStatus::Active as i32,
            }),
            &alice,
        ))
        .await
        .unwrap();
    let ok = h
        .repos()
        .await
        .get_head(bearer(Request::new(pb::GetHeadRequest { repo_id }), &alice))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ok.status.unwrap().code, pb::ErrorCode::Ok as i32);
}

#[tokio::test]
async fn first_registration_over_grpc_auto_approves_the_admin() {
    let h = Harness::start_empty("first-user-grpc").await;

    // 目录未配置：LDAP 登录必须明确报「不可用」，绝不退化成「校验通过」。
    let unconfigured = h
        .auth()
        .await
        .login(Request::new(pb::LoginRequest {
            username: "alice".into(),
            password: PASSWORD.into(),
            source: pb::AuthSource::Ldap as i32,
            remember_me: false,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        unconfigured.status.unwrap().code,
        pb::ErrorCode::LdapUnavailable as i32
    );
    assert!(unconfigured.access_token.is_empty());

    // 空库第一个注册：自动批准为 admin，注册时设置的密码立即可用。
    let reg = h
        .auth()
        .await
        .register(Request::new(pb::RegisterRequest {
            username: "alice".into(),
            display_name: "张爱丽".into(),
            reason: "首位用户".into(),
            password: PASSWORD.into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reg.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert!(reg.auto_approved);
    assert_eq!(reg.state, pb::RegistrationStatus::Approved as i32);
    assert_eq!(reg.granted_role, pb::Role::Admin as i32);

    let logged = h
        .auth()
        .await
        .login(Request::new(pb::LoginRequest {
            username: "alice".into(),
            password: PASSWORD.into(),
            source: pb::AuthSource::Local as i32,
            remember_me: false,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(logged.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(logged.user.unwrap().role, pb::Role::Admin as i32);

    // 第二个人仍是普通待审批申请，审批后才可用同一份密码登录。
    let second = h
        .auth()
        .await
        .register(Request::new(pb::RegisterRequest {
            username: "bob".into(),
            display_name: "李波".into(),
            reason: "申请".into(),
            password: PASSWORD.into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(second.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert!(!second.auto_approved);
    assert_eq!(second.state, pb::RegistrationStatus::Pending as i32);
}

/// 大对象走分块：一条消息装不下的文件也必须能推上去、检下来。
///
/// 这条测试守的是「单文件没有大小上限」这个承诺：客户端把对象切成连续的
/// `ObjectChunk`，服务端重组后入库；检出时再切回来。全程任何一条消息都远小于
/// 文件本身。
#[tokio::test]
async fn big_object_round_trips_in_chunks() {
    use vcs_grpc::CHUNK_BYTES;

    let h = Harness::start("chunks").await;
    let token = login(&h, "alice", PASSWORD).await;

    let repo = h
        .admin()
        .await
        .create_repo_direct(bearer(
            Request::new(pb::CreateRepoDirectRequest {
                repo_name: "media".into(),
                repo_id_hint: String::new(),
                quota_bytes: 64 * 1024 * 1024,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(repo.status.unwrap().code, pb::ErrorCode::Ok as i32);
    let repo_id = repo.repo.unwrap().repo_id;

    // 比 CHUNK_BYTES 大一点：必然切成多块，且最后一块不满。
    let content: Vec<u8> = (0..(CHUNK_BYTES + 12345))
        .map(|i| (i % 251) as u8)
        .collect();
    let hash = hash_bytes(&content);
    let hex = vcs_core::to_hex(&hash);

    let begin = h
        .repos()
        .await
        .begin_commit(bearer(
            Request::new(pb::BeginCommitRequest {
                repo_id: repo_id.clone(),
                base_rev: 0,
                changes: vec![pb::Change {
                    kind: pb::ChangeKind::Add as i32,
                    path: "big.bin".into(),
                    old_hash: String::new(),
                    new_hash: hex.clone(),
                    from_path: String::new(),
                    props: Vec::new(),
                }],
                message: "一个大文件".into(),
                estimated_new_bytes: content.len() as u64,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(begin.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(begin.missing_hashes, vec![hex.clone()]);

    // 客户端侧分块：序号连续、最后一块带 last。
    let push: Vec<pb::ObjectBatch> = content
        .chunks(CHUNK_BYTES)
        .enumerate()
        .map(|(index, piece)| pb::ObjectBatch {
            session_id: begin.session_id.clone(),
            objects: Vec::new(),
            chunks: vec![pb::ObjectChunk {
                hash: hex.clone(),
                kind: pb::ObjectKind::Blob as i32,
                index: index as u32,
                data: piece.to_vec(),
                last: (index + 1) * CHUNK_BYTES >= content.len(),
            }],
        })
        .collect();
    assert_eq!(push.len(), 2, "1 MiB + 12345 字节应切成两块");

    let ack = h
        .repos()
        .await
        .push_objects(bearer(Request::new(tokio_stream::iter(push)), &token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ack.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(ack.received_objects, 1, "分块应按对象计数，不是按块");
    assert_eq!(ack.received_bytes, content.len() as u64);

    let finalize = h
        .repos()
        .await
        .finalize_commit(bearer(
            Request::new(pb::FinalizeCommitRequest {
                session_id: begin.session_id,
                message: String::new(),
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(finalize.status.unwrap().code, pb::ErrorCode::Ok as i32);

    // 检出流：把分块拼回来，必须与原文逐字节一致。
    let mut stream = h
        .repos()
        .await
        .checkout(bearer(
            Request::new(pb::CheckoutRequest {
                repo_id: repo_id.clone(),
                rev: 0,
                paths: Vec::new(),
                depth: pb::Depth::Infinity as i32,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    let mut got: Vec<u8> = Vec::new();
    let mut chunk_messages = 0;
    while let Some(batch) = stream.message().await.unwrap() {
        assert!(batch.objects.is_empty(), "大对象不该走 objects");
        for chunk in &batch.chunks {
            assert_eq!(chunk.hash, hex);
            assert_eq!(
                chunk.index as usize * CHUNK_BYTES,
                got.len(),
                "分块序号必须连续"
            );
            got.extend_from_slice(&chunk.data);
        }
        if !batch.chunks.is_empty() {
            chunk_messages += 1;
        }
    }
    assert!(chunk_messages > 0, "检出大对象必须走分块");
    assert_eq!(got, content);
}

/// 注销 / 回收站链路：注销后立即不可用，列表不再返回，恢复后原样可用，
/// 再次注销后可以立即彻底删除。全程走真实 RPC，验证 proto 契约与鉴权。
#[tokio::test]
async fn recycle_bin_rpcs_round_trip() {
    let h = Harness::start("recycle").await;
    let token = login(&h, "alice", PASSWORD).await;

    let repo = h
        .admin()
        .await
        .create_repo_direct(bearer(
            Request::new(pb::CreateRepoDirectRequest {
                repo_name: "recycle".into(),
                repo_id_hint: String::new(),
                quota_bytes: 0,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner()
        .repo
        .unwrap();

    // 保留期默认 30 天，可以改。
    let policy = h
        .admin()
        .await
        .update_repo_delete_policy(bearer(
            Request::new(pb::UpdateRepoDeletePolicyRequest { grace_days: 7 }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(policy.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(policy.grace_days, 7);

    let deleted = h
        .admin()
        .await
        .delete_repo(bearer(
            Request::new(pb::DeleteRepoRequest {
                repo_id: repo.repo_id.clone(),
                reason: "下线".into(),
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(deleted.status.unwrap().code, pb::ErrorCode::Ok as i32);
    let snapshot = deleted.repo.unwrap();
    assert_eq!(snapshot.status, pb::RepoStatus::Deleted as i32);
    assert!(snapshot.purge_after > snapshot.deleted_at);

    // 客户端拿不到已注销的仓库：ListRepos 为空，GetHead 直接报 REPO_DELETED。
    let listed = h
        .admin()
        .await
        .list_repos(bearer(
            Request::new(pb::ListReposRequest {
                filter: pb::RepoStatus::Active as i32,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(listed.repos.is_empty());

    let head = h
        .repos()
        .await
        .get_head(bearer(
            Request::new(pb::GetHeadRequest {
                repo_id: repo.repo_id.clone(),
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        head.status.unwrap().code,
        pb::ErrorCode::RepoDeleted as i32,
        "已注销的仓库必须回 REPO_DELETED，不能伪装成不存在"
    );

    // 回收站列表带出保留天数与彻底删除时间。
    let bin = h
        .admin()
        .await
        .list_deleted_repos(bearer(
            Request::new(pb::ListDeletedReposRequest { limit: 0 }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(bin.grace_days, 7);
    assert_eq!(bin.repos.len(), 1);
    assert_eq!(bin.repos[0].delete_reason, "下线");

    // 恢复 → 又能正常使用。
    let restored = h
        .admin()
        .await
        .restore_repo(bearer(
            Request::new(pb::RestoreRepoRequest {
                repo_id: repo.repo_id.clone(),
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(restored.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert_eq!(restored.repo.unwrap().status, pb::RepoStatus::Active as i32);

    // 再注销并立即彻底删除：仓库消失。
    h.admin()
        .await
        .delete_repo(bearer(
            Request::new(pb::DeleteRepoRequest {
                repo_id: repo.repo_id.clone(),
                reason: String::new(),
            }),
            &token,
        ))
        .await
        .unwrap();
    let purged = h
        .admin()
        .await
        .purge_repo(bearer(
            Request::new(pb::PurgeRepoRequest {
                repo_id: repo.repo_id.clone(),
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(purged.status.unwrap().code, pb::ErrorCode::Ok as i32);

    let missing = h
        .admin()
        .await
        .get_repo(bearer(
            Request::new(pb::GetRepoQuery {
                repo_id: repo.repo_id,
            }),
            &token,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        missing.status.unwrap().code,
        pb::ErrorCode::RepoNotFound as i32
    );
}

/// 客户端版本分发：管理端上传的安装包对客户端可见，并且能分块完整下发。
///
/// 这条链路没有鉴权（登录前就要能检查更新），所以断言重点在「内容对不对」：
/// 版本比较、last 标记、分块顺序、以及下载回来的字节与原文件完全一致。
#[tokio::test]
async fn client_release_is_pushed_and_streams_back() {
    use vcs_proto::vcs::repo::v1::client_update_service_client::ClientUpdateServiceClient;

    let h = Harness::start("client-update").await;

    // 2.5 MiB：跨过 1 MiB 分块阈值，确保真的走了多片。
    let payload: Vec<u8> = (0..2_500_000usize).map(|i| (i * 31 % 251) as u8).collect();
    let staged = h.root.join("installer.bin");
    std::fs::write(&staged, &payload).unwrap();
    let (hash, size) = vcs_core::hash_file(&staged).unwrap();
    let hash_hex = vcs_core::to_hex(&hash);

    let token = login(&h, "alice", PASSWORD).await;
    let release_id = {
        let guard = h.store.lock().unwrap();
        let session = guard.authenticate(&token).unwrap();
        let release = guard
            .create_client_release(
                &session,
                vcs_server::ClientReleaseUpload {
                    platform: "darwin",
                    version: "0.2.0",
                    file_name: "svn-next-0.2.0.dmg",
                    staged: &staged,
                    content_hash: &hash_hex,
                    size_bytes: size,
                    notes: "修复大文件更新",
                },
            )
            .unwrap();
        release.release_id
    };

    let mut update = ClientUpdateServiceClient::new(h.channel().await);

    // 旧客户端：有新版本，且返回的就是刚上传的那一份。
    let resp = update
        .check_client_update(Request::new(pb::CheckClientUpdateRequest {
            platform: "darwin".into(),
            current_version: "0.1.0".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert!(resp.update_available);
    let latest = resp.latest.expect("应有最新版本");
    assert_eq!(latest.version, "0.2.0");
    assert_eq!(latest.size_bytes, size);
    assert_eq!(latest.content_hash, hash_hex);
    assert_eq!(latest.file_name, "svn-next-0.2.0.dmg");

    // 已经是最新版的客户端：不该再收到推送。
    let resp = update
        .check_client_update(Request::new(pb::CheckClientUpdateRequest {
            platform: "darwin".into(),
            current_version: "0.2.0".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(!resp.update_available, "同版本不该提示更新");

    // Windows 平台没人上传过：没有任何推送。
    let resp = update
        .check_client_update(Request::new(pb::CheckClientUpdateRequest {
            platform: "windows".into(),
            current_version: "0.1.0".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(resp.latest.is_none());

    // 下载：按 index 连续、最后一片带 last，拼起来与原文件逐字节相同。
    let mut stream = update
        .download_client_release(Request::new(pb::DownloadClientReleaseRequest {
            release_id: release_id.clone(),
        }))
        .await
        .unwrap()
        .into_inner();
    let mut collected: Vec<u8> = Vec::new();
    let mut next_index = 0u32;
    let mut saw_last = false;
    while let Some(chunk) = stream.message().await.unwrap() {
        assert_eq!(chunk.index, next_index, "分块序号必须连续");
        assert_eq!(chunk.content_hash, hash_hex);
        assert_eq!(chunk.total_bytes, size);
        next_index += 1;
        collected.extend_from_slice(&chunk.data);
        if chunk.last {
            saw_last = true;
            break;
        }
    }
    assert!(saw_last, "最后一片必须带 last");
    assert_eq!(collected.len() as u64, size);
    assert_eq!(collected, payload, "下载内容必须与原安装包一致");

    // 撤回后不再推送，但文件仍可下载（装了问题版本的客户端要能回滚重装）。
    {
        let guard = h.store.lock().unwrap();
        let session = guard.authenticate(&token).unwrap();
        guard
            .set_client_release_withdrawn(&session, &release_id, true)
            .unwrap();
    }
    let resp = update
        .check_client_update(Request::new(pb::CheckClientUpdateRequest {
            platform: "darwin".into(),
            current_version: "0.1.0".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(!resp.update_available, "已撤回的版本不该再被推送");
    assert!(update
        .download_client_release(Request::new(pb::DownloadClientReleaseRequest {
            release_id,
        }))
        .await
        .is_ok());
}

/// 意见反馈：必须带登录态，落库后管理端能看到「谁提的 + 什么内容」。
#[tokio::test]
async fn client_feedback_requires_login_and_reaches_admin_view() {
    use vcs_proto::vcs::repo::v1::client_feedback_service_client::ClientFeedbackServiceClient;

    let h = Harness::start("client-feedback").await;
    let token = login(&h, "alice", PASSWORD).await;
    let mut client = ClientFeedbackServiceClient::new(h.channel().await);

    let request = |category: &str, content: &str| {
        Request::new(pb::SubmitClientFeedbackRequest {
            category: category.into(),
            content: content.into(),
            contact: "alice@example.com".into(),
            app_version: "0.1.0".into(),
            platform: "darwin".into(),
        })
    };

    // 没带凭证：传输层 UNAUTHENTICATED，客户端据此提示「先登录」。
    let err = client
        .submit_feedback(request("bug", "没有登录也能提吗"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unauthenticated);

    let resp = client
        .submit_feedback(bearer(request("bug", "更新大文件时卡住了"), &token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.status.unwrap().code, pb::ErrorCode::Ok as i32);
    assert!(!resp.feedback_id.is_empty(), "应返回反馈 id");

    // 未知类型是业务错误：正常返回，错误码在 Status 里。
    let resp = client
        .submit_feedback(bearer(request("praise", "很好"), &token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        resp.status.unwrap().code,
        pb::ErrorCode::InvalidArgument as i32
    );

    let guard = h.store.lock().unwrap();
    let session = guard.authenticate(&token).unwrap();
    let items = guard
        .list_client_feedback(&session, Some(false), 10)
        .unwrap();
    assert_eq!(items.len(), 1, "只有合法的那一条应该落库");
    assert_eq!(items[0].content, "更新大文件时卡住了");
    assert_eq!(items[0].username, "alice");
    assert_eq!(items[0].contact, "alice@example.com");
    assert_eq!(items[0].platform, "darwin");
}

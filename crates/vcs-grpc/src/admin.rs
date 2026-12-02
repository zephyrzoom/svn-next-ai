//! `vcs serve` 内置的 Web 管理后台。
//!
//! 与 gRPC 共用同一个 `Arc<Mutex<ServerStore>>`，不另开进程、不复制数据。
//! 静态页面用 `include_str!` 编进二进制，部署时依然只有一个 `vcs` 文件。
//!
//! 鉴权：管理员用本地账号或 LDAP 登录换取现有 JWT，之后每个 `/api/*` 请求都必须
//! 带 `Authorization: Bearer <token>`，服务端校验 token 且要求全局 admin 角色。
//! 仓库级操作以 `Session::system()`（仅服务端内部可构造）执行，这样管理后台能管
//! 任意仓库，而桌面端 / gRPC 客户端依旧受成员门约束。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;

use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{delete, get, post, put};
use axum::Router;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use vcs_core::{
    EffectiveQuota, Error, ErrorCode, RegistrationStatus, RepoCreationStatus, RepoMemberRole,
    RepoStatus, Result as CoreResult, Role,
};
use vcs_server::{
    authenticate_ldap, ActorKind, AdminOverview, AdminUser, ClientFeedback, ClientRelease,
    GcJobStatus, LdapPublicConfig, LdapSettings, LdapTestOutcome, MemberInfo, PurgeCandidate,
    PurgeEstimate, PurgeOutcome, PurgedPathInfo, RegistrationInfo, RepoInfo, RepoQuotaRequestInfo,
    RepoRequestInfo, ServerStore, Session, StorageCapacity, TlsMode, UsageInfo, UserInfo,
    CLIENT_PLATFORMS,
};

use crate::Store;

const INDEX_HTML: &str = include_str!("admin_assets/index.html");
const APP_JS: &str = include_str!("admin_assets/app.js");
const STYLES_CSS: &str = include_str!("admin_assets/styles.css");

/// HTTP 管理端的状态：与 gRPC 共享同一把存储锁。
#[derive(Clone)]
pub struct AdminState {
    store: Store,
}

/// 构造管理端路由。`GET /` 是单页界面，`/api/*` 是 JSON 接口。
pub fn app(store: Store) -> Router {
    let state = AdminState { store };
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(script))
        .route("/styles.css", get(styles))
        .route("/favicon.ico", get(favicon))
        .route("/api/login", post(login))
        .route("/api/session", get(session_info))
        .route("/api/overview", get(overview))
        .route("/api/registrations", get(registrations))
        .route("/api/registrations/:id/approve", post(approve_registration))
        .route("/api/registrations/:id/reject", post(reject_registration))
        .route("/api/repo-requests", get(repo_requests))
        .route("/api/repo-requests/:id/approve", post(approve_repo_request))
        .route("/api/repo-requests/:id/reject", post(reject_repo_request))
        .route("/api/repo-expansions", get(repo_expansions))
        .route(
            "/api/repo-expansions/:id/approve",
            post(approve_repo_expansion),
        )
        .route(
            "/api/repo-expansions/:id/reject",
            post(reject_repo_expansion),
        )
        .route("/api/storage", get(storage))
        .route("/api/users", get(users).post(create_user))
        .route("/api/users/search", get(search_users))
        .route("/api/users/:id/status", post(set_user_status))
        .route("/api/users/:id/role", post(set_user_role))
        .route("/api/repos", get(repos).post(create_repo))
        .route("/api/repos/deleted", get(deleted_repos))
        .route("/api/repos/:id/status", post(set_repo_status))
        .route("/api/repos/:id/delete", post(delete_repo))
        .route("/api/repos/:id/restore", post(restore_repo))
        .route("/api/repos/:id/destroy", post(purge_repo))
        .route(
            "/api/repo-delete-policy",
            get(get_delete_policy).put(set_delete_policy),
        )
        .route("/api/repos/:id/members", get(members).post(add_member))
        .route(
            "/api/repos/:id/members/:username",
            put(set_member_role).delete(remove_member),
        )
        .route("/api/repos/:id/quota", get(repo_quota).put(set_repo_quota))
        .route(
            "/api/quota-defaults",
            get(quota_defaults).put(set_quota_defaults),
        )
        .route("/api/ldap", get(ldap_config).put(save_ldap_config))
        .route("/api/ldap/test", post(test_ldap))
        .route("/api/repos/:id/candidates", get(purge_candidates))
        .route("/api/repos/:id/estimate", post(estimate_purge))
        .route("/api/repos/:id/purge", post(purge))
        .route("/api/repos/:id/purged", get(purged))
        .route("/api/repos/:id/gc", post(run_gc))
        .route("/api/repos/:id/gc/:job_id", get(gc_status))
        .route(
            "/api/client-releases",
            get(client_releases)
                .post(upload_client_release)
                // 安装包动辄上百 MiB：这个路由单独抬高请求体上限（其余接口仍是默认 2 MiB）。
                // 鉴权发生在 handler 里，而 multipart 解析在 handler 之前，所以上限
                // 本身就是未认证请求能消耗的上限，别设成「无限」。
                .layer(DefaultBodyLimit::max(MAX_CLIENT_RELEASE_BYTES)),
        )
        .route(
            "/api/client-releases/:id/withdraw",
            post(withdraw_client_release),
        )
        .route("/api/client-releases/:id", delete(delete_client_release))
        .route("/api/client-feedback", get(client_feedback))
        .route(
            "/api/client-feedback/:id/handled",
            post(mark_client_feedback_handled),
        )
        .route("/api/client-feedback/:id", delete(delete_client_feedback))
        .with_state(state)
}

/// 单个安装包的上限。留足余量（Electron 打包产物通常 80~150 MiB）。
const MAX_CLIENT_RELEASE_BYTES: usize = 1024 * 1024 * 1024;

/// 绑定并运行 HTTP 管理端，直到进程退出。
#[allow(dead_code)]
pub async fn serve(
    store: Store,
    listen: SocketAddr,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    serve_with_listener(store, listener).await
}

/// 用已绑定好的 listener 运行 HTTP 管理端。
///
/// `vcs serve` 会在拉起 gRPC 之前先完成绑定，这样端口被占用时能立刻失败，
/// 不会出现「gRPC 已经就绪、管理端却悄悄没起来」的半残状态。
pub async fn serve_with_listener(
    store: Store,
    listener: tokio::net::TcpListener,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    axum::serve(listener, app(store)).await?;
    Ok(())
}

// ---------------- 静态资源 ----------------

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn script() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        APP_JS,
    )
}

async fn styles() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLES_CSS,
    )
}

async fn favicon() -> StatusCode {
    StatusCode::NO_CONTENT
}

// ---------------- 鉴权与统一响应 ----------------

fn failure(status: StatusCode, message: impl Into<String>, code: Option<String>) -> Response {
    (
        status,
        Json(json!({ "ok": false, "message": message.into(), "code": code })),
    )
        .into_response()
}

fn success(data: Value) -> Response {
    Json(json!({ "ok": true, "data": data })).into_response()
}

/// 所有管理接口共用：取 token → 校验 → 必须是全局 admin。
async fn admin_session(
    state: &AdminState,
    headers: &HeaderMap,
) -> std::result::Result<Session, Response> {
    let raw = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let token = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
        .unwrap_or(raw)
        .trim()
        .to_string();
    if token.is_empty() {
        return Err(failure(StatusCode::UNAUTHORIZED, "请先登录管理端", None));
    }
    let store = state.store.clone();
    let checked = tokio::task::spawn_blocking(move || {
        let guard = store.lock().unwrap_or_else(|e| e.into_inner());
        guard.authenticate(&token)
    })
    .await;
    match checked {
        Ok(Ok(session)) if session.role == Role::Admin && session.permits("admin") => Ok(session),
        Ok(Ok(_)) => Err(failure(
            StatusCode::FORBIDDEN,
            "仅管理员可访问 Web 管理端",
            None,
        )),
        Ok(Err(err)) => Err(failure(
            StatusCode::UNAUTHORIZED,
            err.message,
            Some(format!("{:?}", err.code)),
        )),
        Err(join) => Err(failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("鉴权任务异常：{join}"),
            None,
        )),
    }
}

/// 把同步的存储调用挪到 blocking 线程池，并把业务错误统一成 JSON。
async fn run<F>(state: &AdminState, f: F) -> Response
where
    F: FnOnce(&ServerStore) -> CoreResult<Value> + Send + 'static,
{
    let store = state.store.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let guard = store.lock().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    })
    .await;
    match outcome {
        Ok(Ok(data)) => success(data),
        Ok(Err(err)) => failure(
            StatusCode::BAD_REQUEST,
            err.message,
            Some(format!("{:?}", err.code)),
        ),
        Err(join) => failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("管理操作异常：{join}"),
            None,
        ),
    }
}

/// 管理后台以系统身份执行仓库级操作：绕过成员门，但保留真实 user_id 供审计。
fn elevated(session: &Session) -> Session {
    let mut actor = session.clone();
    actor.kind = ActorKind::System;
    actor
}

// ---------------- 请求体小工具 ----------------

fn s(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn u(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn b(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn strings(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 全局身份只有两种：`admin` 是管理员，其余（含老库的 readonly / writer）都是普通用户。
fn parse_role(text: &str) -> Role {
    match text.trim().to_ascii_lowercase().as_str() {
        "admin" => Role::Admin,
        _ => Role::User,
    }
}

fn parse_member_role(text: &str) -> RepoMemberRole {
    match text.trim().to_ascii_lowercase().as_str() {
        "owner" => RepoMemberRole::Owner,
        "maintainer" => RepoMemberRole::Maintainer,
        "reader" => RepoMemberRole::Reader,
        _ => RepoMemberRole::Writer,
    }
}

fn parse_reg_status(text: &str) -> Option<RegistrationStatus> {
    match text.to_ascii_lowercase().as_str() {
        "pending" => Some(RegistrationStatus::Pending),
        "approved" => Some(RegistrationStatus::Approved),
        "rejected" => Some(RegistrationStatus::Rejected),
        "expired" => Some(RegistrationStatus::Expired),
        _ => None,
    }
}

fn parse_request_status(text: &str) -> Option<RepoCreationStatus> {
    match text.to_ascii_lowercase().as_str() {
        "pending" => Some(RepoCreationStatus::Pending),
        "approved" => Some(RepoCreationStatus::Approved),
        "rejected" => Some(RepoCreationStatus::Rejected),
        "expired" => Some(RepoCreationStatus::Expired),
        _ => None,
    }
}

/// 只接受启用 / 停用 / 归档；注销与恢复必须走专用接口，避免误把仓库「改回启用」。
fn parse_repo_status(text: &str) -> Option<RepoStatus> {
    match text.to_ascii_lowercase().as_str() {
        "active" => Some(RepoStatus::Active),
        "disabled" => Some(RepoStatus::Disabled),
        "archived" => Some(RepoStatus::Archived),
        _ => None,
    }
}

// ---------------- 响应转换 ----------------

fn reg_json(r: &RegistrationInfo) -> Value {
    json!({
        "request_id": r.request_id, "username": r.username,
        "display_name": r.display_name, "reason": r.reason,
        "state": format!("{:?}", r.state), "submitted_at": r.submitted_at,
        "decided_at": r.decided_at, "decided_by": r.decided_by,
        "decision_note": r.decision_note, "expires_at": r.expires_at,
    })
}

fn repo_request_json(r: &RepoRequestInfo) -> Value {
    json!({
        "request_id": r.request_id, "requester_user_id": r.requester_user_id,
        "repo_name": r.repo_name, "reason": r.reason,
        "requested_quota_bytes": r.requested_quota_bytes,
        "state": format!("{:?}", r.state), "submitted_at": r.submitted_at,
        "decided_at": r.decided_at, "decided_by": r.decided_by,
        "decision_note": r.decision_note, "expires_at": r.expires_at,
        "approved_repo_id": r.approved_repo_id,
    })
}

fn repo_expansion_json(r: &RepoQuotaRequestInfo) -> Value {
    json!({
        "request_id": r.request_id, "repo_id": r.repo_id, "repo_name": r.repo_name,
        "requester_user_id": r.requester_user_id,
        "increment_bytes": r.increment_bytes,
        "quota_before_bytes": r.quota_before_bytes,
        "target_quota_bytes": r.target_bytes(),
        "reason": r.reason,
        "state": format!("{:?}", r.state), "submitted_at": r.submitted_at,
        "decided_at": r.decided_at, "decided_by": r.decided_by,
        "decision_note": r.decision_note, "expires_at": r.expires_at,
    })
}

fn storage_json(cap: &StorageCapacity) -> Value {
    json!({
        "total_bytes": cap.total_bytes,
        "available_bytes": cap.available_bytes,
        "used_bytes": cap.used_bytes,
    })
}

fn repo_json(r: &RepoInfo) -> Value {
    json!({
        "repo_id": r.repo_id, "name": r.name, "head_rev": r.head_rev,
        "status": format!("{:?}", r.status), "owner_user_id": r.owner_user_id,
        "deleted_at": r.deleted_at, "purge_after": r.purge_after,
        "delete_reason": r.delete_reason,
    })
}

fn user_json(u: &UserInfo) -> Value {
    json!({
        "user_id": u.user_id, "username": u.username,
        "display_name": u.display_name, "role": format!("{:?}", u.role),
        "status": format!("{:?}", u.status),
    })
}

fn admin_user_json(u: &AdminUser) -> Value {
    json!({
        "user_id": u.user_id, "username": u.username,
        "display_name": u.display_name, "source": u.source,
        "status": u.status, "role": u.role,
        "created_at": u.created_at, "last_login_at": u.last_login_at,
    })
}

fn member_json(m: &MemberInfo) -> Value {
    json!({
        "user_id": m.user_id, "username": m.username,
        "display_name": m.display_name, "role": format!("{:?}", m.role),
    })
}

fn quota_json(q: &EffectiveQuota) -> Value {
    json!({
        "bytes": q.bytes,
        "source": format!("{:?}", q.source),
    })
}

fn usage_json(u: &UsageInfo) -> Value {
    json!({
        "logical_bytes": u.logical_bytes, "used_bytes": u.used_bytes,
        "object_count": u.object_count, "file_count": u.file_count,
        "quota": quota_json(&u.quota),
    })
}

fn overview_json(o: &AdminOverview) -> Value {
    json!({
        "users": o.users, "active_users": o.active_users,
        "repos": o.repos, "active_repos": o.active_repos,
        "pending_registrations": o.pending_registrations,
        "pending_repo_requests": o.pending_repo_requests,
        "pending_quota_requests": o.pending_quota_requests,
        "objects": o.objects, "object_bytes": o.object_bytes,
        "purged_pending": o.purged_pending,
        "deleted_repos": o.deleted_repos,
        "pending_feedback": o.pending_feedback,
    })
}

fn candidate_json(c: &PurgeCandidate) -> Value {
    json!({
        "path": c.path, "logical_bytes": c.logical_bytes,
        "unique_bytes": c.unique_bytes, "first_seen_rev": c.first_seen_rev,
        "last_modified_rev": c.last_modified_rev,
    })
}

fn estimate_json(e: &PurgeEstimate) -> Value {
    json!({
        "paths": e.paths, "logical_bytes": e.logical_bytes,
        "reclaimable_bytes": e.reclaimable_bytes, "shared_bytes": e.shared_bytes,
        "affected_revisions": e.affected_revisions, "shared_paths": e.shared_paths,
        "kept_by": e.kept_by,
    })
}

fn purge_outcome_json(p: &PurgeOutcome) -> Value {
    json!({
        "purge_id": p.purge_id, "rev": p.rev, "gc_job_id": p.gc_job_id,
        "deleted": p.deleted, "estimate": estimate_json(&p.estimate),
    })
}

fn purged_json(p: &PurgedPathInfo) -> Value {
    json!({
        "purge_id": p.purge_id, "path": p.path, "state": p.state,
        "reason": p.reason, "purged_by": p.purged_by,
        "created_at": p.created_at, "activated_at": p.activated_at,
    })
}

fn gc_json(g: &GcJobStatus) -> Value {
    json!({
        "job_id": g.job_id, "state": g.state,
        "progress_percent": g.progress_percent, "marked_objects": g.marked_objects,
        "swept_objects": g.swept_objects, "reclaimed_bytes": g.reclaimed_bytes,
        "error": g.error,
    })
}

fn ldap_json(c: &LdapPublicConfig) -> Value {
    let cfg = &c.settings;
    json!({
        "host": cfg.host, "port": cfg.port, "tls_mode": cfg.tls_mode.as_str(),
        "base_dn": cfg.base_dn, "bind_dn": cfg.bind_dn,
        "bind_password": "", "bind_password_set": c.bind_password_set,
        "user_filter": cfg.user_filter, "group_filter": cfg.group_filter,
        "attr_username": cfg.attr_username, "attr_display_name": cfg.attr_display_name,
        "enabled": cfg.enabled,
        "group_roles": cfg.group_roles.iter().map(|(dn, role)| {
            format!("{dn}={}", match role {
                Role::Admin => "admin", Role::User => "user",
            })
        }).collect::<Vec<_>>().join("\n"),
    })
}

fn ldap_test_json(t: &LdapTestOutcome) -> Value {
    json!({ "bound_dn": t.bound_dn, "user_count_sample": t.user_count_sample })
}

fn client_feedback_json(f: &ClientFeedback) -> Value {
    json!({
        "feedback_id": f.feedback_id, "user_id": f.user_id,
        "username": f.username, "display_name": f.display_name,
        "category": f.category, "content": f.content, "contact": f.contact,
        "app_version": f.app_version, "platform": f.platform,
        "created_at": f.created_at,
        "handled_at": f.handled_at, "handled_by": f.handled_by,
    })
}

fn client_release_json(r: &ClientRelease) -> Value {
    json!({
        "release_id": r.release_id, "platform": r.platform, "version": r.version,
        "file_name": r.file_name, "size_bytes": r.size_bytes,
        "content_hash": r.content_hash, "notes": r.notes,
        "uploaded_at": r.uploaded_at, "uploaded_by": r.uploaded_by,
        "withdrawn": r.withdrawn,
    })
}

/// 把界面表单还原成完整的目录配置；`bind_password` 留空由调用方沿用旧值。
fn ldap_from_body(v: &Value) -> CoreResult<LdapSettings> {
    let mut cfg = LdapSettings {
        host: s(v, "host"),
        port: u(v, "port") as u16,
        tls_mode: TlsMode::parse(&s(v, "tls_mode"))?,
        base_dn: s(v, "base_dn"),
        bind_dn: s(v, "bind_dn"),
        bind_password: s(v, "bind_password"),
        user_filter: s(v, "user_filter"),
        group_filter: s(v, "group_filter"),
        attr_username: s(v, "attr_username"),
        attr_display_name: s(v, "attr_display_name"),
        enabled: b(v, "enabled"),
        group_roles: Vec::new(),
    };
    for line in s(v, "group_roles").lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (dn, role) = line.rsplit_once('=').ok_or_else(|| {
            Error::new(
                ErrorCode::InvalidArgument,
                "组映射每行应为 <组DN>=<admin|user>",
            )
        })?;
        cfg.group_roles
            .push((dn.trim().to_string(), parse_role(role)));
    }
    Ok(cfg)
}

fn ldap_with_password(store: &ServerStore, body: &Value) -> CoreResult<LdapSettings> {
    let mut cfg = ldap_from_body(body)?;
    if cfg.bind_password.is_empty() {
        if let Some(previous) = store.ldap_config()? {
            cfg.bind_password = previous.bind_password;
        }
    }
    Ok(cfg)
}

// ---------------- 登录 / 会话 ----------------

async fn login(State(state): State<AdminState>, Json(body): Json<Value>) -> Response {
    let username = s(&body, "username");
    let password = s(&body, "password");
    let source = s(&body, "source");
    run(&state, move |store| {
        let (token, user) = if source.eq_ignore_ascii_case("LDAP") {
            let cfg = store.ldap_config()?.filter(|c| c.enabled).ok_or_else(|| {
                Error::new(ErrorCode::LdapUnavailable, "LDAP 登录尚未配置或未启用")
            })?;
            let profile = authenticate_ldap(&cfg, &username, &password)?;
            store.login_ldap(&profile)?
        } else {
            store.login(&username, &password)?
        };
        if user.role != Role::Admin {
            return Err(Error::new(
                ErrorCode::PermissionDenied,
                "仅管理员可登录 Web 管理端",
            ));
        }
        Ok(json!({
            "token": token,
            "user": user_json(&user),
        }))
    })
    .await
}

async fn session_info(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    success(json!({
        "user_id": session.user_id,
        "username": session.username,
        "role": format!("{:?}", session.role),
    }))
}

// ---------------- 概览 / 审批 ----------------

async fn overview(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let mut value = overview_json(&store.admin_overview(&session)?);
        // 概览同时给出数据卷的真实容量：按仓库计量的用量会被回收站 / 共享内容放大或缩小，
        // 真正决定「还能不能扩容」的是这块盘还剩多少。探测失败不该把整个概览拖垮，
        // 界面在拿不到数字时显示「—」。
        if let Value::Object(ref mut map) = value {
            let storage = store
                .storage_capacity()
                .map(|cap| storage_json(&cap))
                .unwrap_or(Value::Null);
            map.insert("storage".into(), storage);
        }
        Ok(value)
    })
    .await
}

async fn registrations(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let filter = q.get("state").and_then(|v| parse_reg_status(v));
    run(&state, move |store| {
        let items = store.list_registrations(&session, filter, 200)?;
        Ok(json!({ "items": items.iter().map(reg_json).collect::<Vec<_>>() }))
    })
    .await
}

async fn approve_registration(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        // 审批只放行，不选类型：通过即普通用户，申请人在注册时已经设好密码。
        let out = store.approve_registration(&session, &id)?;
        Ok(json!({ "user_id": out.user_id }))
    })
    .await
}

async fn reject_registration(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let reason = s(&body, "reason");
    run(&state, move |store| {
        store.reject_registration(&session, &id, &reason)?;
        Ok(json!({}))
    })
    .await
}

async fn repo_requests(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let filter = q.get("state").and_then(|v| parse_request_status(v));
    run(&state, move |store| {
        let items = store.list_repo_requests(&session, filter, 200)?;
        Ok(json!({ "items": items.iter().map(repo_request_json).collect::<Vec<_>>() }))
    })
    .await
}

async fn approve_repo_request(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let note = s(&body, "note");
    run(&state, move |store| {
        let repo = store.approve_repo_request(&session, &id, &note)?;
        Ok(json!({ "repo": repo_json(&repo) }))
    })
    .await
}

async fn reject_repo_request(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let reason = s(&body, "reason");
    run(&state, move |store| {
        store.reject_repo_request(&session, &id, &reason)?;
        Ok(json!({}))
    })
    .await
}

// ---------------- 扩容审批 ----------------

async fn repo_expansions(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let filter = q.get("state").and_then(|v| parse_request_status(v));
    run(&state, move |store| {
        let items = store.list_repo_quota_requests(&session, filter, 200)?;
        Ok(json!({
            "items": items.iter().map(repo_expansion_json).collect::<Vec<_>>(),
            // 审批人要判断的是「磁盘还放得下吗」，把容量一起带回来省一次请求。
            "storage": storage_json(&store.storage_capacity()?),
            "step_bytes": vcs_core::REPO_QUOTA_EXPANSION_STEP_BYTES,
        }))
    })
    .await
}

async fn approve_repo_expansion(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let note = s(&body, "note");
    run(&state, move |store| {
        let effective = store.approve_repo_quota_request(&session, &id, &note)?;
        Ok(json!({ "quota_bytes": effective.bytes }))
    })
    .await
}

async fn reject_repo_expansion(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let reason = s(&body, "reason");
    run(&state, move |store| {
        store.reject_repo_quota_request(&session, &id, &reason)?;
        Ok(json!({}))
    })
    .await
}

/// 数据卷容量：扩容审批的依据，也在概览页展示。
async fn storage(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        store.require_admin_action(&session, "查看磁盘容量")?;
        Ok(json!({ "storage": storage_json(&store.storage_capacity()?) }))
    })
    .await
}

// ---------------- 用户 ----------------

async fn users(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let items = store.admin_list_users(&session, 500)?;
        Ok(json!({ "items": items.iter().map(admin_user_json).collect::<Vec<_>>() }))
    })
    .await
}

async fn create_user(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let username = s(&body, "username");
    let display_name = s(&body, "display_name");
    let password = s(&body, "password");
    let role = parse_role(&s(&body, "role"));
    run(&state, move |store| {
        Ok(json!({ "user": user_json(&store.create_user(
            &session, &username, &display_name, &password, role,
        )?) }))
    })
    .await
}

async fn search_users(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let _session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let query = q.get("q").cloned().unwrap_or_default();
    run(&state, move |store| {
        let items = store.search_users(&query, 20)?;
        Ok(json!({ "items": items.iter().map(|u| json!({
            "user_id": u.user_id, "username": u.username, "display_name": u.display_name,
        })).collect::<Vec<_>>() }))
    })
    .await
}

async fn set_user_status(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let active = b(&body, "active");
    run(&state, move |store| {
        store.admin_set_user_status(&session, &id, active)?;
        Ok(json!({}))
    })
    .await
}

async fn set_user_role(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let role = parse_role(&s(&body, "role"));
    run(&state, move |store| {
        store.admin_set_user_role(&session, &id, role)?;
        Ok(json!({}))
    })
    .await
}

// ---------------- 仓库 / 成员 / 配额 ----------------

async fn repos(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let items = store.admin_list_repos(&session, None)?;
        // 已注销的仓库单独放回收站：混在「全部仓库」里会让人以为它还能用。
        let live: Vec<&RepoInfo> = items.iter().filter(|r| !r.status.is_deleted()).collect();
        let mut out = Vec::with_capacity(live.len());
        for repo in live {
            let mut item = repo_json(repo);
            // 配额与用量一起带出来，省得列表每行再单独请求一次；
            // 用量走 head_rev 缓存，刷新列表不会每次都把历史树重走一遍。
            if let Ok((quota, used_bytes)) = store.repo_quota_usage(&repo.repo_id) {
                item["quota"] = json!({
                    "effective": quota_json(&quota),
                    "used_bytes": used_bytes,
                });
            }
            out.push(item);
        }
        Ok(json!({ "items": out }))
    })
    .await
}

async fn create_repo(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let name = s(&body, "name");
    let quota_bytes = u(&body, "quota_bytes");
    run(&state, move |store| {
        Ok(json!({ "repo": repo_json(&store.create_repo_direct(&session, &name, quota_bytes)?) }))
    })
    .await
}

async fn set_repo_status(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let status = match parse_repo_status(&s(&body, "status")) {
        Some(status) => status,
        None => return failure(StatusCode::BAD_REQUEST, "未知的仓库状态", None),
    };
    run(&state, move |store| {
        Ok(json!({ "repo": repo_json(&store.set_repo_status(&elevated(&session), &id, status)?) }))
    })
    .await
}

/// 注销仓库（进入回收站）。管理员在这里做的是与客户端 owner 完全相同的动作，
/// 只是不需要成员资格；保留期与恢复能力一致。
async fn delete_repo(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let reason = s(&body, "reason");
    run(&state, move |store| {
        let repo = store.delete_repo(&elevated(&session), &id, &reason)?;
        let grace_days = store.repo_delete_grace_days()?;
        Ok(json!({ "repo": repo_json(&repo), "grace_days": grace_days }))
    })
    .await
}

async fn restore_repo(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let repo = store.restore_repo(&session, &id)?;
        Ok(json!({ "repo": repo_json(&repo) }))
    })
    .await
}

/// 立即彻底删除：不可撤销，前端必须二次确认。
async fn purge_repo(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let outcome = store.purge_repo(&session, &id)?;
        Ok(json!({
            "repo_id": outcome.repo_id,
            "freed_objects": outcome.freed_objects,
            "reclaimed_bytes": outcome.reclaimed_bytes,
        }))
    })
    .await
}

async fn deleted_repos(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let items = store.list_deleted_repos(&session, 500)?;
        let grace_days = store.repo_delete_grace_days()?;
        Ok(json!({
            "items": items.iter().map(repo_json).collect::<Vec<_>>(),
            "grace_days": grace_days,
        }))
    })
    .await
}

async fn get_delete_policy(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        store.require_admin_action(&session, "查看仓库注销保留期")?;
        Ok(json!({ "grace_days": store.repo_delete_grace_days()? }))
    })
    .await
}

async fn set_delete_policy(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let days = u(&body, "grace_days").min(3650) as u32;
    run(&state, move |store| {
        let days = store.set_repo_delete_grace_days(&session, days)?;
        Ok(json!({ "grace_days": days }))
    })
    .await
}

async fn members(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let items = store.list_members(&elevated(&session), &id)?;
        Ok(json!({ "items": items.iter().map(member_json).collect::<Vec<_>>() }))
    })
    .await
}

async fn add_member(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let username = s(&body, "username");
    let role = parse_member_role(&s(&body, "role"));
    run(&state, move |store| {
        store.add_member(&elevated(&session), &id, &username, role)?;
        Ok(json!({}))
    })
    .await
}

async fn set_member_role(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path((id, username)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let role = parse_member_role(&s(&body, "role"));
    run(&state, move |store| {
        let member = store.set_member_role(&elevated(&session), &id, &username, role)?;
        Ok(json!({ "member": member_json(&member) }))
    })
    .await
}

async fn remove_member(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path((id, username)): Path<(String, String)>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        store.remove_member(&elevated(&session), &id, &username)?;
        Ok(json!({}))
    })
    .await
}

async fn repo_quota(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        store.require_admin_action(&session, "查看仓库配额")?;
        let quota_bytes = store.repo_quota_override(&id)?;
        let default_bytes = store.quota_defaults()?;
        Ok(json!({
            "quota_bytes": quota_bytes,
            "effective": quota_json(&store.effective_quota(&id)?),
            "usage": usage_json(&store.usage(&id)?),
            "defaults": { "bytes": default_bytes },
        }))
    })
    .await
}

async fn set_repo_quota(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let quota_bytes = u(&body, "quota_bytes");
    let inherit = b(&body, "inherit");
    run(&state, move |store| {
        let effective = store.set_repo_quota(&elevated(&session), &id, quota_bytes, inherit)?;
        Ok(json!({ "effective": quota_json(&effective) }))
    })
    .await
}

async fn quota_defaults(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        store.require_admin_action(&session, "查看全局配额")?;
        let bytes = store.quota_defaults()?;
        Ok(json!({ "bytes": bytes }))
    })
    .await
}

async fn set_quota_defaults(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let quota_bytes = u(&body, "quota_bytes");
    run(&state, move |store| {
        let effective = store.set_default_quota(&session, quota_bytes)?;
        Ok(json!({ "effective": quota_json(&effective) }))
    })
    .await
}

// ---------------- LDAP 目录设置 ----------------

async fn ldap_config(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let cfg = store.ldap_config_public(Some(&session))?;
        Ok(match cfg {
            Some(public) => ldap_json(&public),
            None => json!({
                "host": "", "port": 636, "tls_mode": "ldaps",
                "base_dn": "", "bind_dn": "", "bind_password": "",
                "bind_password_set": false,
                "user_filter": "(uid={username})", "group_filter": "",
                "attr_username": "uid", "attr_display_name": "cn",
                "enabled": false, "group_roles": "",
            }),
        })
    })
    .await
}

async fn save_ldap_config(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let cfg = ldap_with_password(store, &body)?;
        store.set_ldap_config(Some(&session), &cfg)?;
        Ok(json!({}))
    })
    .await
}

async fn test_ldap(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let cfg = ldap_with_password(store, &body)?;
        Ok(ldap_test_json(
            &store.test_ldap_config(Some(&session), &cfg)?,
        ))
    })
    .await
}

// ---------------- 空间治理 ----------------

async fn purge_candidates(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let items = store.list_purge_candidates(&elevated(&session), &id, 100)?;
        Ok(json!({ "items": items.iter().map(candidate_json).collect::<Vec<_>>() }))
    })
    .await
}

async fn estimate_purge(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let paths = strings(&body, "paths");
    run(&state, move |store| {
        Ok(estimate_json(&store.estimate_purge(
            &elevated(&session),
            &id,
            &paths,
        )?))
    })
    .await
}

async fn purge(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let paths = strings(&body, "paths");
    let reason = s(&body, "reason");
    run(&state, move |store| {
        Ok(purge_outcome_json(&store.purge(
            &elevated(&session),
            &id,
            &paths,
            &reason,
        )?))
    })
    .await
}

async fn purged(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let items = store.list_purged_paths(&elevated(&session), &id)?;
        Ok(json!({ "items": items.iter().map(purged_json).collect::<Vec<_>>() }))
    })
    .await
}

async fn run_gc(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        Ok(gc_json(&store.run_gc(&elevated(&session), &id)?))
    })
    .await
}

async fn gc_status(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path((id, job_id)): Path<(String, String)>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        Ok(gc_json(&store.gc_status(
            &elevated(&session),
            &id,
            &job_id,
        )?))
    })
    .await
}

// ---------------- 客户端版本分发 ----------------
//
// 上传：multipart/form-data，字段 platform / version / notes / file。
// 文件**流式写入暂存目录**再登记，全程不把安装包读进内存；哈希与大小在落盘后
// 用 `vcs_core::hash_file` 单趟算出（blake3，客户端下载完用它校验）。
//
// 推送判定不在这一层：管理端只负责「有哪些版本」，哪个版本会被推给客户端
// 由 `ServerStore::latest_client_release` 决定（同平台版本号最高且未撤回）。

async fn client_releases(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        let items = store.list_client_releases(&session)?;
        // 每个平台「当前推送的是哪一版」单独带出来：界面不用自己再比一遍版本号，
        // 也避免前端与后端的版本比较规则漂移成两套。
        let mut latest = serde_json::Map::new();
        for platform in CLIENT_PLATFORMS {
            let value = store
                .latest_client_release(platform)?
                .map(|r| json!({ "release_id": r.release_id, "version": r.version }))
                .unwrap_or(Value::Null);
            latest.insert(platform.to_string(), value);
        }
        Ok(json!({
            "items": items.iter().map(client_release_json).collect::<Vec<_>>(),
            "latest": Value::Object(latest),
            "platforms": CLIENT_PLATFORMS,
            "max_bytes": MAX_CLIENT_RELEASE_BYTES,
        }))
    })
    .await
}

async fn upload_client_release(
    State(state): State<AdminState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    let mut platform = String::new();
    let mut version = String::new();
    let mut notes = String::new();
    let mut staged: Option<(PathBuf, String, u64)> = None;

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(err) => {
                return failure(
                    StatusCode::BAD_REQUEST,
                    format!("上传数据格式错误（安装包过大或连接中断）：{err}"),
                    None,
                )
            }
        };
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "platform" => platform = field.text().await.unwrap_or_default(),
            "version" => version = field.text().await.unwrap_or_default(),
            "notes" => notes = field.text().await.unwrap_or_default(),
            "file" => {
                let file_name = field.file_name().unwrap_or("installer.bin").to_string();
                match persist_upload(&state, field, &file_name).await {
                    Ok(done) => staged = Some(done),
                    Err(resp) => return resp,
                }
            }
            _ => {
                // 未知字段直接丢弃：多传一个说明字段不该让整次上传失败。
            }
        }
    }

    let Some((staged_path, file_name, size)) = staged else {
        return failure(StatusCode::BAD_REQUEST, "请选择要上传的安装包文件", None);
    };

    // 落盘后单趟算哈希：上传路径上多读一遍本地文件，换来「边写边算」那套
    // 复杂逻辑不需要出现在 HTTP handler 里。
    let hash_path = staged_path.clone();
    let hashed = tokio::task::spawn_blocking(move || vcs_core::hash_file(&hash_path)).await;
    let (hash_hex, actual_size) = match hashed {
        Ok(Ok((hash, bytes))) => (vcs_core::to_hex(&hash), bytes),
        Ok(Err(err)) => {
            let _ = std::fs::remove_file(&staged_path);
            return failure(
                StatusCode::BAD_REQUEST,
                format!("读取已上传文件失败：{err}"),
                None,
            );
        }
        Err(join) => {
            let _ = std::fs::remove_file(&staged_path);
            return failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("计算文件哈希失败：{join}"),
                None,
            );
        }
    };
    if actual_size == 0 {
        let _ = std::fs::remove_file(&staged_path);
        return failure(StatusCode::BAD_REQUEST, "安装包是空文件", None);
    }

    let store = state.store.clone();
    let finalize_path = staged_path.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let guard = store.lock().unwrap_or_else(|e| e.into_inner());
        guard.create_client_release(
            &session,
            vcs_server::ClientReleaseUpload {
                platform: &platform,
                version: &version,
                file_name: &file_name,
                staged: &finalize_path,
                content_hash: &hash_hex,
                size_bytes: actual_size,
                notes: &notes,
            },
        )
    })
    .await;
    match outcome {
        Ok(Ok(release)) => success(json!({
            "release": client_release_json(&release),
            "received_bytes": size,
        })),
        Ok(Err(err)) => {
            // 登记失败（版本重复、版本号不合法……）就别把暂存文件留下。
            let _ = std::fs::remove_file(&staged_path);
            failure(
                StatusCode::BAD_REQUEST,
                err.message,
                Some(format!("{:?}", err.code)),
            )
        }
        Err(join) => failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("登记客户端版本失败：{join}"),
            None,
        ),
    }
}

/// 把一个 multipart 文件字段流式写进暂存目录，返回（路径、文件名、字节数）。
async fn persist_upload(
    state: &AdminState,
    mut field: axum::extract::multipart::Field<'_>,
    file_name: &str,
) -> std::result::Result<(PathBuf, String, u64), Response> {
    let token = format!(
        "up-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let store = state.store.clone();
    let path = match tokio::task::spawn_blocking(move || {
        let guard = store.lock().unwrap_or_else(|e| e.into_inner());
        guard.client_release_staging_path(&token)
    })
    .await
    {
        Ok(Ok(path)) => path,
        Ok(Err(err)) => {
            return Err(failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                err.message,
                Some(format!("{:?}", err.code)),
            ))
        }
        Err(join) => {
            return Err(failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("准备上传目录失败：{join}"),
                None,
            ))
        }
    };

    let mut file = match tokio::fs::File::create(&path).await {
        Ok(file) => file,
        Err(err) => {
            return Err(failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("创建暂存文件失败：{err}"),
                None,
            ))
        }
    };
    let mut size = 0u64;
    loop {
        match field.chunk().await {
            Ok(Some(chunk)) => {
                size += chunk.len() as u64;
                if size > MAX_CLIENT_RELEASE_BYTES as u64 {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(failure(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!(
                            "安装包超过上限（{} MiB）",
                            MAX_CLIENT_RELEASE_BYTES / 1024 / 1024
                        ),
                        None,
                    ));
                }
                if let Err(err) = file.write_all(&chunk).await {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(failure(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("写入安装包失败：{err}"),
                        None,
                    ));
                }
            }
            Ok(None) => break,
            Err(err) => {
                drop(file);
                let _ = std::fs::remove_file(&path);
                return Err(failure(
                    StatusCode::BAD_REQUEST,
                    format!("读取上传数据失败：{err}"),
                    None,
                ));
            }
        }
    }
    if let Err(err) = file.flush().await {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("保存安装包失败：{err}"),
            None,
        ));
    }
    drop(file);
    Ok((path, file_name.to_string(), size))
}

async fn withdraw_client_release(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let withdrawn = b(&body, "withdrawn");
    run(&state, move |store| {
        let release = store.set_client_release_withdrawn(&session, &id, withdrawn)?;
        Ok(json!({ "release": client_release_json(&release) }))
    })
    .await
}

async fn delete_client_release(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        store.delete_client_release(&session, &id)?;
        Ok(json!({}))
    })
    .await
}

// ---------------- 客户端意见反馈 ----------------
//
// 只读列表 + 标记处理 + 删除。反馈内容原样返回（前端按纯文本渲染，不解析 Markdown），
// 分类标签由前端映射；服务端只校验取值在 bug / idea / other 里。

async fn client_feedback(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let handled = match query.get("handled").map(String::as_str) {
        Some("pending") => Some(false),
        Some("handled") => Some(true),
        _ => None,
    };
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(200);
    run(&state, move |store| {
        let items = store.list_client_feedback(&session, handled, limit)?;
        Ok(json!({
            "items": items.iter().map(client_feedback_json).collect::<Vec<_>>(),
            "pending": store.pending_client_feedback_count(&session)?,
        }))
    })
    .await
}

async fn mark_client_feedback_handled(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let handled = b(&body, "handled");
    run(&state, move |store| {
        let item = store.set_client_feedback_handled(&session, &id, handled)?;
        Ok(json!({ "feedback": client_feedback_json(&item) }))
    })
    .await
}

async fn delete_client_feedback(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let session = match admin_session(&state, &headers).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    run(&state, move |store| {
        store.delete_client_feedback(&session, &id)?;
        Ok(json!({}))
    })
    .await
}

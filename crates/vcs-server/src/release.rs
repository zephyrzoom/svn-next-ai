//! 桌面客户端版本分发：安装包元数据、推送判定与文件落盘。
//!
//! 管理端上传安装包 → 存进 `<store>/client-releases/<release_id>/<file_name>`，
//! 元数据进 `client_releases` 表；客户端启动后用**自己的版本号**问一次
//! `latest_newer_than`，有更新的就下载。
//!
//! ## 推送模型
//!
//! 没有「设为最新」的开关：**同一平台里版本号最高的未撤回记录就是当前推送版本**。
//! 上传 0.2.0 后所有 0.1.x 的客户端都会被告知有新版；撤回 0.2.0，推送立刻回落到
//! 0.1.x，不需要管理员再点一次「切换」。
//!
//! 版本号比较写在 [`compare_versions`]：按 `.` 拆成数字段逐段比，缺省段当 0，
//! `-` 之后是预发布标识（`0.2.0-beta.2` < `0.2.0`）。这个规则与客户端里的实现
//! （`desktop/src/main/update.ts`）必须一致——两边只有一处判定就够，但客户端也要
//! 能在「服务端说 0.2.0 更新」之后自己做一次 sanity check。

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension};

use super::*;

/// 安装包所在目录（store 根下的 `client-releases/`）。
pub const CLIENT_RELEASES_DIR: &str = "client-releases";

/// 上传中的临时目录：文件名是随机的，写入完成才移动到 `<release_id>/` 下。
/// 进程启动时整个清空——上传没走完就退出的话，这些文件没有任何引用。
const STAGING_DIR: &str = "incoming";

/// 管理端可上传的平台。与 Electron 的 `process.platform` 一一对应，
/// 客户端上报的也是这三个值。
pub const CLIENT_PLATFORMS: [&str; 3] = ["darwin", "windows", "linux"];

/// 一份安装包的元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientRelease {
    pub release_id: String,
    pub platform: String,
    pub version: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub content_hash: String,
    pub notes: String,
    pub uploaded_at: i64,
    pub uploaded_by: String,
    /// 撤回后不再被推送，但记录与文件都留着（已知 bug 的版本要能回滚着用）。
    pub withdrawn: bool,
}

/// 一次上传的入参。单独成结构是因为字段本来就多（平台 / 版本 / 文件名 / 暂存路径 /
/// 哈希 / 大小 / 说明），摊成七个参数后调用点全是位置参数，读起来分不清谁是谁。
pub struct ClientReleaseUpload<'a> {
    pub platform: &'a str,
    pub version: &'a str,
    pub file_name: &'a str,
    /// 已经写好内容的暂存文件；登记成功会被移动进 `<release_id>/`。
    pub staged: &'a Path,
    pub content_hash: &'a str,
    pub size_bytes: u64,
    pub notes: &'a str,
}

impl ClientRelease {
    /// 文件在本机的绝对路径。调用方保证记录真实存在。
    pub fn relative_path(&self) -> PathBuf {
        Path::new(CLIENT_RELEASES_DIR)
            .join(&self.release_id)
            .join(&self.file_name)
    }
}

/// 版本号是否合法：`数字(.数字)*`，可带 `-预发布`（字母数字点）。
///
/// 不接受 `v` 前缀与构建元数据（`+build`）：客户端从 package.json 读到的就是这个格式，
/// 放开更多写法只会让「为什么这个版本不被推送」变成一道猜谜题。
pub fn validate_version(version: &str) -> Result<()> {
    let text = version.trim();
    if text.is_empty() {
        return Err(Error::new(ErrorCode::InvalidArgument, "版本号不能为空"));
    }
    let (core, pre) = match text.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (text, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return Err(Error::new(
            ErrorCode::InvalidArgument,
            "版本号应为 1~4 段数字，例如 1.2.0",
        ));
    }
    for part in parts {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::new(
                ErrorCode::InvalidArgument,
                "版本号应为 1~4 段数字，例如 1.2.0",
            ));
        }
    }
    if let Some(pre) = pre {
        if pre.is_empty()
            || !pre
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            return Err(Error::new(
                ErrorCode::InvalidArgument,
                "预发布标识只能包含字母、数字、点与连字符，例如 0.2.0-beta.1",
            ));
        }
    }
    Ok(())
}

/// 比较两个版本号：`a < b` / `a == b` / `a > b`。
///
/// 规则与语义化版本一致到足以覆盖本项目：
/// 1. 主版本按 `.` 拆成数字段逐段比较，缺的段当 0（`1.2` == `1.2.0`）；
/// 2. 带 `-` 的预发布版本小于同号正式版（`0.2.0-beta` < `0.2.0`）；
/// 3. 两边都是预发布时，按 `.` 拆开逐段比：纯数字按数值、其余按字典序，数字段 < 字母段。
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let (a_core, a_pre) = split_version(a);
    let (b_core, b_pre) = split_version(b);
    for index in 0..a_core.len().max(b_core.len()) {
        let left = a_core.get(index).copied().unwrap_or(0);
        let right = b_core.get(index).copied().unwrap_or(0);
        match left.cmp(&right) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    match (a_pre, b_pre) {
        (None, None) => Ordering::Equal,
        // 正式版永远大于同号预发布版。
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(left), Some(right)) => {
            let left: Vec<&str> = left.split('.').collect();
            let right: Vec<&str> = right.split('.').collect();
            for index in 0..left.len().max(right.len()) {
                match (left.get(index), right.get(index)) {
                    (None, None) => break,
                    // 预发布标识少的那个更小：1.0.0-beta < 1.0.0-beta.1
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                    (Some(l), Some(r)) => match (l.parse::<u64>(), r.parse::<u64>()) {
                        (Ok(l), Ok(r)) => match l.cmp(&r) {
                            Ordering::Equal => continue,
                            other => return other,
                        },
                        // 数字段优先级低于字母段（语义化版本第 11 条）。
                        (Ok(_), Err(_)) => return Ordering::Less,
                        (Err(_), Ok(_)) => return Ordering::Greater,
                        (Err(_), Err(_)) => match l.cmp(r) {
                            Ordering::Equal => continue,
                            other => return other,
                        },
                    },
                }
            }
            Ordering::Equal
        }
    }
}

fn split_version(text: &str) -> (Vec<u64>, Option<&str>) {
    let (core, pre) = match text.trim().split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (text.trim(), None),
    };
    let parts = core
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect();
    (parts, pre)
}

/// 平台名归一化：只接受三个枚举值，空串按当前编译目标猜一个（CLI 调试用）。
pub fn normalize_platform(text: &str) -> Result<String> {
    let value = text.trim().to_ascii_lowercase();
    if value.is_empty() {
        let guess = if cfg!(target_os = "macos") {
            "darwin"
        } else if cfg!(windows) {
            "windows"
        } else {
            "linux"
        };
        return Ok(guess.to_string());
    }
    if CLIENT_PLATFORMS.contains(&value.as_str()) {
        Ok(value)
    } else {
        Err(Error::new(
            ErrorCode::InvalidArgument,
            format!("未知平台 {text}，只支持 darwin / windows / linux"),
        ))
    }
}

impl ServerStore {
    /// 安装包根目录。上传前 `create_dir_all`，保证第一次上传不会因为目录不存在失败。
    pub fn client_releases_dir(&self) -> PathBuf {
        self.root.join(CLIENT_RELEASES_DIR)
    }

    /// 上传暂存路径：管理端先写到这里，写完后连同哈希一起交给
    /// [`ServerStore::create_client_release`]。
    pub fn client_release_staging_path(&self, token: &str) -> Result<PathBuf> {
        let dir = self.client_releases_dir().join(STAGING_DIR);
        fs::create_dir_all(&dir).map_err(|e| io("创建客户端上传暂存目录失败", &dir, e))?;
        Ok(dir.join(token))
    }

    /// 清空上传暂存：进程启动时调用。中断的上传没有任何引用，留着只会占盘。
    ///
    /// 只删**一小时以前**的暂存文件：`vcs serve` 运行期间另一个 `vcs` 进程
    /// （`server info` 之类）打开同一个存储时，不能把正在进行的上传删掉。
    pub fn sweep_client_release_staging(&self) -> Result<()> {
        let dir = self.client_releases_dir().join(STAGING_DIR);
        if !dir.exists() {
            return Ok(());
        }
        let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let entries = fs::read_dir(&dir).map_err(|e| io("读取客户端上传暂存目录失败", &dir, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| io("读取客户端上传暂存文件失败", &dir, e))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .map(|mtime| mtime < cutoff)
                .unwrap_or(false);
            if stale {
                fs::remove_file(&path).map_err(|e| io("清理客户端上传暂存文件失败", &path, e))?;
            }
        }
        Ok(())
    }

    /// 全部安装包（管理端列表）。按上传时间倒序，撤回的也列出来。
    pub fn list_client_releases(&self, actor: &Session) -> Result<Vec<ClientRelease>> {
        self.require_admin_action(actor, "查看客户端版本")?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT release_id, platform, version, file_name, size_bytes, content_hash,
                        notes, uploaded_at, uploaded_by, withdrawn
                 FROM client_releases ORDER BY uploaded_at DESC, version DESC",
            )
            .map_err(db("查询客户端版本失败"))?;
        let rows = stmt
            .query_map([], release_row)
            .map_err(db("查询客户端版本失败"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db("读取客户端版本失败"))?);
        }
        Ok(out)
    }

    /// 登记一份新上传的安装包：把暂存文件移进 `<release_id>/`，再写元数据。
    ///
    /// `staged` 是管理端写好的完整文件；`content_hash` / `size_bytes` 由调用方在
    /// 流式写入时顺带算出（避免为了哈希再读一遍上百 MiB 的文件）。
    pub fn create_client_release(
        &self,
        actor: &Session,
        upload: ClientReleaseUpload<'_>,
    ) -> Result<ClientRelease> {
        self.require_admin_action(actor, "上传客户端版本")?;
        let platform = normalize_platform(upload.platform)?;
        let version = upload.version.trim().to_string();
        validate_version(&version)?;
        let file_name = sanitize_file_name(upload.file_name)?;
        let staged = upload.staged;
        let content_hash = upload.content_hash;
        let size_bytes = upload.size_bytes;
        let notes = upload.notes;
        if content_hash.trim().is_empty() {
            return Err(Error::new(ErrorCode::InvalidArgument, "缺少内容哈希"));
        }
        if size_bytes == 0 {
            return Err(Error::new(ErrorCode::InvalidArgument, "安装包是空文件"));
        }
        let existed: Option<String> = self
            .conn
            .query_row(
                "SELECT release_id FROM client_releases WHERE platform = ?1 AND version = ?2",
                params![platform, version],
                |r| r.get(0),
            )
            .optional()
            .map_err(db("查询客户端版本失败"))?;
        if existed.is_some() {
            return Err(Error::new(
                ErrorCode::InvalidArgument,
                format!("{platform} 平台已经有 {version} 这个版本，先删除旧记录再上传"),
            ));
        }

        let release_id = new_id("cl");
        let dir = self.client_releases_dir().join(&release_id);
        fs::create_dir_all(&dir).map_err(|e| io("创建客户端版本目录失败", &dir, e))?;
        let target = dir.join(&file_name);
        // 同一块数据卷内 rename 是原子的；暂存目录与目标目录都在 store 根下。
        fs::rename(staged, &target).map_err(|e| io("保存客户端安装包失败", &target, e))?;

        let now = now_secs();
        let inserted = self.conn.execute(
            "INSERT INTO client_releases
                (release_id, platform, version, file_name, size_bytes, content_hash,
                 notes, uploaded_at, uploaded_by, withdrawn)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0)",
            params![
                release_id,
                platform,
                version,
                file_name,
                size_bytes as i64,
                content_hash,
                notes.trim(),
                now,
                actor.user_id,
            ],
        );
        if let Err(err) = inserted {
            // 写库失败就别留下孤儿文件。
            let _ = fs::remove_dir_all(&dir);
            return Err(db("登记客户端版本失败")(err));
        }
        self.audit(
            "",
            &actor.user_id,
            "client.release_upload",
            &release_id,
            Some(&format!("{platform} {version}（{size_bytes} 字节）")),
        )?;

        Ok(ClientRelease {
            release_id,
            platform,
            version,
            file_name,
            size_bytes,
            content_hash: content_hash.to_string(),
            notes: notes.trim().to_string(),
            uploaded_at: now,
            uploaded_by: actor.user_id.clone(),
            withdrawn: false,
        })
    }

    /// 撤回 / 恢复推送状态。撤回不删文件：已经装了出问题版本的客户端仍能重新拿到它。
    pub fn set_client_release_withdrawn(
        &self,
        actor: &Session,
        release_id: &str,
        withdrawn: bool,
    ) -> Result<ClientRelease> {
        self.require_admin_action(actor, "调整客户端推送状态")?;
        let flag = if withdrawn { 1 } else { 0 };
        let changed = self
            .conn
            .execute(
                "UPDATE client_releases SET withdrawn = ?1 WHERE release_id = ?2",
                params![flag, release_id],
            )
            .map_err(db("更新客户端版本状态失败"))?;
        if changed == 0 {
            return Err(Error::new(
                ErrorCode::InvalidArgument,
                "客户端版本不存在（可能已被删除）",
            ));
        }
        self.audit(
            "",
            &actor.user_id,
            if withdrawn {
                "client.release_withdraw"
            } else {
                "client.release_restore"
            },
            release_id,
            None,
        )?;
        self.client_release_by_id(release_id)?
            .map(|(release, _)| release)
            .ok_or_else(|| Error::new(ErrorCode::InvalidArgument, "客户端版本不存在"))
    }

    /// 彻底删除：元数据与安装包一起删掉。已安装旧客户端的用户下次检查只会看到别的版本。
    pub fn delete_client_release(&self, actor: &Session, release_id: &str) -> Result<()> {
        self.require_admin_action(actor, "删除客户端版本")?;
        let release = self
            .client_release_by_id(release_id)?
            .map(|(release, _)| release)
            .ok_or_else(|| Error::new(ErrorCode::InvalidArgument, "客户端版本不存在"))?;
        self.conn
            .execute(
                "DELETE FROM client_releases WHERE release_id = ?1",
                params![release_id],
            )
            .map_err(db("删除客户端版本失败"))?;
        let dir = self.client_releases_dir().join(&release.release_id);
        // 文件删不掉不算失败：记录已经没了，残留目录下一次启动会被 sweep 掉。
        let _ = fs::remove_dir_all(&dir);
        self.audit(
            "",
            &actor.user_id,
            "client.release_delete",
            release_id,
            Some(&format!("{} {}", release.platform, release.version)),
        )?;
        Ok(())
    }

    /// 按 release_id 取记录与文件路径。**不做鉴权**：下载接口免认证，
    /// 里面只有安装包，没有任何仓库数据。
    pub fn client_release_by_id(
        &self,
        release_id: &str,
    ) -> Result<Option<(ClientRelease, PathBuf)>> {
        let row: Option<ClientRelease> = self
            .conn
            .query_row(
                "SELECT release_id, platform, version, file_name, size_bytes, content_hash,
                        notes, uploaded_at, uploaded_by, withdrawn
                 FROM client_releases WHERE release_id = ?1",
                params![release_id],
                release_row,
            )
            .optional()
            .map_err(db("查询客户端版本失败"))?;
        Ok(row.map(|release| {
            let path = self.root.join(release.relative_path());
            (release, path)
        }))
    }

    /// 某平台当前推送的版本：所有未撤回记录里版本号最高的那一份。
    pub fn latest_client_release(&self, platform: &str) -> Result<Option<ClientRelease>> {
        let platform = normalize_platform(platform)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT release_id, platform, version, file_name, size_bytes, content_hash,
                        notes, uploaded_at, uploaded_by, withdrawn
                 FROM client_releases WHERE platform = ?1 AND withdrawn = 0",
            )
            .map_err(db("查询客户端版本失败"))?;
        let rows = stmt
            .query_map(params![platform], release_row)
            .map_err(db("查询客户端版本失败"))?;
        let mut best: Option<ClientRelease> = None;
        for row in rows {
            let row = row.map_err(db("读取客户端版本失败"))?;
            best = match best {
                None => Some(row),
                Some(current) => {
                    // 版本相同不可能（UNIQUE），这里只挑更大的。
                    if compare_versions(&row.version, &current.version) == Ordering::Greater {
                        Some(row)
                    } else {
                        Some(current)
                    }
                }
            };
        }
        Ok(best)
    }

    /// 客户端检查更新：只有推送版本比自己的版本新时才回 `Some`。
    ///
    /// `current_version` 为空表示「只想知道最新版本」（管理端 / 调试用），此时
    /// 永远返回最新的一份。版本号本身不合法也按「未知版本」处理返回最新——
    /// 老客户端可能有奇怪的版本串，但它们照样该被推送。
    pub fn client_update_for(
        &self,
        platform: &str,
        current_version: &str,
    ) -> Result<Option<ClientRelease>> {
        let latest = self.latest_client_release(platform)?;
        let Some(latest) = latest else {
            return Ok(None);
        };
        let current = current_version.trim();
        if current.is_empty() || validate_version(current).is_err() {
            return Ok(Some(latest));
        }
        if compare_versions(&latest.version, current) == Ordering::Greater {
            Ok(Some(latest))
        } else {
            Ok(None)
        }
    }
}

fn release_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClientRelease> {
    Ok(ClientRelease {
        release_id: row.get(0)?,
        platform: row.get(1)?,
        version: row.get(2)?,
        file_name: row.get(3)?,
        size_bytes: row.get::<_, i64>(4)? as u64,
        content_hash: row.get(5)?,
        notes: row.get(6)?,
        uploaded_at: row.get(7)?,
        uploaded_by: row.get(8)?,
        withdrawn: row.get::<_, i64>(9)? != 0,
    })
}

/// 文件名清洗：只留最后一段、去掉路径分隔符与控制字符。
///
/// 客户端会按这个名字落盘，所以不能让 `../` 或绝对路径进来。
pub fn sanitize_file_name(raw: &str) -> Result<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '\'')
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return Err(Error::new(ErrorCode::InvalidArgument, "安装包文件名不合法"));
    }
    Ok(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_numeric_segments() {
        assert_eq!(compare_versions("0.1.0", "0.2.0"), Ordering::Less);
        assert_eq!(compare_versions("0.10.0", "0.9.9"), Ordering::Greater);
        assert_eq!(compare_versions("1.2", "1.2.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.2.0", "1.2.0"), Ordering::Equal);
        assert_eq!(compare_versions("2.0.0", "10.0.0"), Ordering::Less);
    }

    #[test]
    fn prerelease_sorts_before_final() {
        assert_eq!(compare_versions("0.2.0-beta.1", "0.2.0"), Ordering::Less);
        assert_eq!(compare_versions("0.2.0", "0.2.0-rc.1"), Ordering::Greater);
        assert_eq!(
            compare_versions("0.2.0-alpha", "0.2.0-beta"),
            Ordering::Less
        );
        assert_eq!(
            compare_versions("0.2.0-beta.2", "0.2.0-beta.10"),
            Ordering::Less
        );
        // 数字段优先级低于字母段：1.0.0-1 < 1.0.0-alpha
        assert_eq!(compare_versions("1.0.0-1", "1.0.0-alpha"), Ordering::Less);
    }

    #[test]
    fn version_validation_rejects_noise() {
        assert!(validate_version("0.1.0").is_ok());
        assert!(validate_version("1.2.3.4").is_ok());
        assert!(validate_version("0.2.0-beta.1").is_ok());
        assert!(validate_version("").is_err());
        assert!(validate_version("v1.2.0").is_err());
        assert!(validate_version("1.2.x").is_err());
        assert!(validate_version("1.2.0+meta").is_err());
    }

    #[test]
    fn file_names_are_reduced_to_a_basename() {
        assert_eq!(
            sanitize_file_name("/tmp/svn-next.dmg").unwrap(),
            "svn-next.dmg"
        );
        assert_eq!(sanitize_file_name("..\\evil.exe").unwrap(), "evil.exe");
        assert!(sanitize_file_name("..").is_err());
        assert!(sanitize_file_name("").is_err());
    }

    #[test]
    fn platform_accepts_only_known_values() {
        assert_eq!(normalize_platform("darwin").unwrap(), "darwin");
        assert_eq!(normalize_platform(" WINDOWS ").unwrap(), "windows");
        assert!(normalize_platform("android").is_err());
    }
}

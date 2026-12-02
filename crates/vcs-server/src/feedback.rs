//! 桌面客户端的意见反馈：提交、管理端查看、标记处理。
//!
//! 设计上刻意保持「一张单据」的形态：没有状态机、没有通知回执、不做工单流转。
//! 桌面端只负责「说清问题」，管理端只负责「看完点掉」——两端都不需要理解对方的
//! 业务，出问题也只需要看 `client_feedback` 一张表。
//!
//! 用户名与姓名在这里存快照：账号可能被改名或停用，但「当时是谁提的」要一直
//! 看得到；`user_id` 仍保留，便于按账号追溯。

use rusqlite::{params, OptionalExtension};

use super::*;

/// 可选的反馈类型。与 proto 的字符串取值一致，未知值一律拒绝——不做「猜一下
/// 用户想说什么」这种兼容，宁可让他重选一次。
pub const FEEDBACK_CATEGORIES: [&str; 3] = ["bug", "idea", "other"];

/// 正文字数上限（按字符数，不是字节数）。
pub const FEEDBACK_MAX_CHARS: usize = 4000;

/// 联系方式上限。只是给管理员回信用的，不校验格式。
const CONTACT_MAX_CHARS: usize = 200;

/// 同一用户两次提交的最小间隔（秒）：防止连点或脚本刷屏，正常人手速不会触发。
const FEEDBACK_MIN_INTERVAL_SECS: i64 = 5;

/// 查询列清单。`handled_by` 落库存的是 user_id（与审计一致），展示时换成用户名：
/// 管理端不该让人对着 `u_xxx` 猜是谁处理的。
const FEEDBACK_COLUMNS: &str = "feedback_id, user_id, username, display_name, category, content, \
     contact, app_version, platform, created_at, handled_at, \
     COALESCE((SELECT u.username FROM users u WHERE u.user_id = client_feedback.handled_by), handled_by)";

/// 一条反馈。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientFeedback {
    pub feedback_id: String,
    pub user_id: String,
    pub username: String,
    pub display_name: String,
    pub category: String,
    pub content: String,
    pub contact: String,
    pub app_version: String,
    pub platform: String,
    pub created_at: i64,
    /// 为空表示还没处理。
    pub handled_at: Option<i64>,
    pub handled_by: Option<String>,
}

impl ServerStore {
    /// 提交一条反馈。`actor` 必须是已登录用户（gRPC 侧从 Bearer token 解析）。
    pub fn submit_client_feedback(
        &self,
        actor: &Session,
        category: &str,
        content: &str,
        contact: &str,
        app_version: &str,
        platform: &str,
    ) -> Result<ClientFeedback> {
        let category = category.trim().to_ascii_lowercase();
        if !FEEDBACK_CATEGORIES.contains(&category.as_str()) {
            return Err(Error::new(
                ErrorCode::InvalidArgument,
                format!("未知的反馈类型 {category}，只支持 bug / idea / other"),
            ));
        }
        let content = content.trim();
        if content.is_empty() {
            return Err(Error::new(ErrorCode::InvalidArgument, "反馈内容不能为空"));
        }
        if content.chars().count() > FEEDBACK_MAX_CHARS {
            return Err(Error::new(
                ErrorCode::InvalidArgument,
                format!("反馈内容最多 {FEEDBACK_MAX_CHARS} 字"),
            ));
        }
        let contact = contact.trim();
        if contact.chars().count() > CONTACT_MAX_CHARS {
            return Err(Error::new(
                ErrorCode::InvalidArgument,
                format!("联系方式最多 {CONTACT_MAX_CHARS} 字"),
            ));
        }

        let now = now_secs();
        // 连点保护：同一账号 5 秒内只收一条。网络重试也会落在这里，
        // 因此客户端重复提交不会在管理端堆出两条一模一样的反馈。
        let last: Option<i64> = self
            .conn
            .query_row(
                "SELECT created_at FROM client_feedback
                 WHERE user_id = ?1 ORDER BY created_at DESC LIMIT 1",
                params![actor.user_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(db("查询最近反馈失败"))?;
        if let Some(last) = last {
            if now - last < FEEDBACK_MIN_INTERVAL_SECS {
                return Err(Error::new(
                    ErrorCode::InvalidArgument,
                    "提交得太频繁了，请稍后再试",
                ));
            }
        }

        let feedback_id = new_id("fb");
        self.conn
            .execute(
                "INSERT INTO client_feedback
                    (feedback_id, user_id, username, display_name, category, content,
                     contact, app_version, platform, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    feedback_id,
                    actor.user_id,
                    actor.username,
                    actor.display_name,
                    category,
                    content,
                    contact,
                    app_version.trim(),
                    platform.trim(),
                    now,
                ],
            )
            .map_err(db("保存反馈失败"))?;

        self.audit(
            "",
            &actor.user_id,
            "client.feedback_submit",
            &feedback_id,
            Some(&category),
        )?;

        Ok(ClientFeedback {
            feedback_id,
            user_id: actor.user_id.clone(),
            username: actor.username.clone(),
            display_name: actor.display_name.clone(),
            category,
            content: content.to_string(),
            contact: contact.to_string(),
            app_version: app_version.trim().to_string(),
            platform: platform.trim().to_string(),
            created_at: now,
            handled_at: None,
            handled_by: None,
        })
    }

    /// 管理端查看反馈。`handled` 为 `None` 表示不过滤，`Some(false)` 只看待处理。
    pub fn list_client_feedback(
        &self,
        actor: &Session,
        handled: Option<bool>,
        limit: usize,
    ) -> Result<Vec<ClientFeedback>> {
        self.require_admin_action(actor, "查看客户端反馈")?;
        let (filter, order) = match handled {
            Some(true) => ("WHERE handled_at IS NOT NULL", "handled_at"),
            Some(false) => ("WHERE handled_at IS NULL", "created_at"),
            None => ("", "created_at"),
        };
        let sql = format!(
            "SELECT {FEEDBACK_COLUMNS} FROM client_feedback {filter} ORDER BY {order} DESC LIMIT ?1"
        );
        let mut stmt = self.conn.prepare(&sql).map_err(db("查询客户端反馈失败"))?;
        let rows = stmt
            .query_map(params![limit.clamp(1, 500) as i64], feedback_row)
            .map_err(db("查询客户端反馈失败"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(db("读取客户端反馈失败"))?);
        }
        Ok(out)
    }

    /// 标记已处理 / 撤销标记。
    pub fn set_client_feedback_handled(
        &self,
        actor: &Session,
        feedback_id: &str,
        handled: bool,
    ) -> Result<ClientFeedback> {
        self.require_admin_action(actor, "处理客户端反馈")?;
        let changed = if handled {
            self.conn
                .execute(
                    "UPDATE client_feedback SET handled_at = ?1, handled_by = ?2
                     WHERE feedback_id = ?3",
                    params![now_secs(), actor.user_id, feedback_id],
                )
                .map_err(db("更新反馈状态失败"))?
        } else {
            self.conn
                .execute(
                    "UPDATE client_feedback SET handled_at = NULL, handled_by = NULL
                     WHERE feedback_id = ?1",
                    params![feedback_id],
                )
                .map_err(db("更新反馈状态失败"))?
        };
        if changed == 0 {
            return Err(Error::new(
                ErrorCode::InvalidArgument,
                "反馈不存在（可能已被删除）",
            ));
        }
        self.audit(
            "",
            &actor.user_id,
            if handled {
                "client.feedback_handled"
            } else {
                "client.feedback_reopen"
            },
            feedback_id,
            None,
        )?;
        self.client_feedback_by_id(feedback_id)?
            .ok_or_else(|| Error::new(ErrorCode::InvalidArgument, "反馈不存在"))
    }

    /// 删除一条反馈。管理端确认无用后才会走这里。
    pub fn delete_client_feedback(&self, actor: &Session, feedback_id: &str) -> Result<()> {
        self.require_admin_action(actor, "删除客户端反馈")?;
        let changed = self
            .conn
            .execute(
                "DELETE FROM client_feedback WHERE feedback_id = ?1",
                params![feedback_id],
            )
            .map_err(db("删除反馈失败"))?;
        if changed == 0 {
            return Err(Error::new(ErrorCode::InvalidArgument, "反馈不存在"));
        }
        self.audit(
            "",
            &actor.user_id,
            "client.feedback_delete",
            feedback_id,
            None,
        )?;
        Ok(())
    }

    /// 待处理条数：管理端概览的「待办」用。
    pub fn pending_client_feedback_count(&self, actor: &Session) -> Result<i64> {
        self.require_admin_action(actor, "查看客户端反馈")?;
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM client_feedback WHERE handled_at IS NULL",
                [],
                |r| r.get(0),
            )
            .map_err(db("统计待处理反馈失败"))
    }

    fn client_feedback_by_id(&self, feedback_id: &str) -> Result<Option<ClientFeedback>> {
        let sql = format!("SELECT {FEEDBACK_COLUMNS} FROM client_feedback WHERE feedback_id = ?1");
        self.conn
            .query_row(&sql, params![feedback_id], feedback_row)
            .optional()
            .map_err(db("查询客户端反馈失败"))
    }
}

fn feedback_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClientFeedback> {
    Ok(ClientFeedback {
        feedback_id: row.get(0)?,
        user_id: row.get(1)?,
        username: row.get(2)?,
        display_name: row.get(3)?,
        category: row.get(4)?,
        content: row.get(5)?,
        contact: row.get(6)?,
        app_version: row.get(7)?,
        platform: row.get(8)?,
        created_at: row.get(9)?,
        handled_at: row.get(10)?,
        handled_by: row.get(11)?,
    })
}

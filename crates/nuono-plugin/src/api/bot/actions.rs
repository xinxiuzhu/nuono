//! Bot 平台扩展动作（群管理、好友/群信息、文件、转发消息与互动等）。

use super::{Bot, SendableMessage};
use crate::error::{NuonoError, Result};
use serde_json::{Value, json};

impl Bot {
    /// 撤回消息
    pub async fn recall(&self, message_id: i64) -> Result<()> {
        self.fire("delete_msg", json!({"message_id": message_id}))
            .await
    }

    /// 发送点赞
    pub async fn send_like(&self, user_id: i64, times: i32) -> Result<()> {
        self.fire("send_like", json!({"user_id": user_id, "times": times}))
            .await
    }

    /// 设置群成员名片
    pub async fn set_group_card(&self, group_id: i64, user_id: i64, card: String) -> Result<()> {
        self.fire(
            "set_group_card",
            json!({"group_id": group_id, "user_id": user_id, "card": card}),
        )
        .await
    }

    /// 踢出群成员
    pub async fn set_group_kick(
        &self,
        group_id: i64,
        user_id: i64,
        reject_add_request: bool,
    ) -> Result<()> {
        self.fire(
            "set_group_kick",
            json!({"group_id": group_id, "user_id": user_id, "reject_add_request": reject_add_request}),
        )
        .await
    }

    /// 禁言群成员
    pub async fn set_group_ban(&self, group_id: i64, user_id: i64, duration: i32) -> Result<()> {
        self.fire(
            "set_group_ban",
            json!({"group_id": group_id, "user_id": user_id, "duration": duration}),
        )
        .await
    }

    /// 获取群成员信息
    pub async fn get_group_member_info(&self, group_id: i64, user_id: i64) -> Result<Value> {
        self.query(
            "get_group_member_info",
            json!({"group_id": group_id, "user_id": user_id}),
        )
        .await
    }

    /// 获取好友列表
    pub async fn get_friend_list(&self) -> Result<Vec<Value>> {
        self.query_list("get_friend_list", json!({})).await
    }

    /// 获取群列表
    pub async fn get_group_list(&self) -> Result<Vec<Value>> {
        self.query_list("get_group_list", json!({})).await
    }

    /// 主动发送消息到指定目标（不需要当前消息上下文）
    /// 对应 gsuid_core 的 bot.target_send
    pub async fn target_send(
        &self,
        target_type: &str,
        target_id: i64,
        message: impl Into<SendableMessage>,
    ) -> Result<()> {
        let rich_target = self.rich_reply_target().map(|mut route| {
            route.kind = if target_type == "group" {
                crate::api::routed::RuntimeTargetKind::Group {
                    group_id: target_id.to_string(),
                }
            } else {
                crate::api::routed::RuntimeTargetKind::Private {
                    user_id: target_id.to_string(),
                }
            };
            route
        });
        let (msg, _) = self
            .prepare_rich(rich_target.as_ref(), message.into())
            .await?;
        let msg = msg.into_json();
        let (action, params) = match target_type {
            "group" => (
                "send_group_msg",
                json!({ "group_id": target_id, "message": msg }),
            ),
            "user" | "private" => (
                "send_private_msg",
                json!({ "user_id": target_id, "message": msg }),
            ),
            _ => {
                return Err(NuonoError::Validation(format!(
                    "未知的目标类型: {}",
                    target_type
                )));
            }
        };

        self.fire(action, params).await
    }

    // ── 消息查询（标准 v11；跨平台消息反查请使用 `Bot::get_message`） ──

    /// 展开合并转发消息的内容（同时携带标准 OneBot v11 `id` 与 NapCat/go-cqhttp `message_id`）。
    pub async fn get_forward_msg(&self, message_id: impl Into<String>) -> Result<Value> {
        let id = message_id.into();
        self.query("get_forward_msg", json!({"id": id, "message_id": id}))
            .await
    }

    /// 接收图片后取下载信息（file_id 来自消息里的 image 段）。
    pub async fn get_image(&self, file: impl Into<String>) -> Result<Value> {
        self.query("get_image", json!({"file": file.into()})).await
    }

    /// 接收语音后转码取文件（`out_format` 如 "mp3"、"wav"）。
    pub async fn get_record(&self, file: impl Into<String>, out_format: &str) -> Result<Value> {
        self.query(
            "get_record",
            json!({"file": file.into(), "out_format": out_format}),
        )
        .await
    }

    // ── 合并转发（go-cqhttp 扩展，NapCat 支持） ──

    /// 发送合并转发到群。`messages` 为 node 段数组，
    /// 用 [`crate::api::MessageSegment::node_with_info`] 构造。
    pub async fn send_group_forward_msg(
        &self,
        group_id: i64,
        messages: &[crate::api::MessageSegment],
    ) -> Result<()> {
        let wire: Vec<Value> = messages
            .iter()
            .map(crate::api::MessageSegment::to_json)
            .collect();
        self.fire(
            "send_group_forward_msg",
            json!({"group_id": group_id, "messages": wire}),
        )
        .await
    }

    /// 发送合并转发到私聊。
    pub async fn send_private_forward_msg(
        &self,
        user_id: i64,
        messages: &[crate::api::MessageSegment],
    ) -> Result<()> {
        let wire: Vec<Value> = messages
            .iter()
            .map(crate::api::MessageSegment::to_json)
            .collect();
        self.fire(
            "send_private_forward_msg",
            json!({"user_id": user_id, "messages": wire}),
        )
        .await
    }

    /// 单条转发某消息到好友（NapCat 扩展）。
    pub async fn forward_friend_single_msg(&self, user_id: i64, message_id: i64) -> Result<()> {
        self.fire(
            "forward_friend_single_msg",
            json!({"user_id": user_id, "message_id": message_id}),
        )
        .await
    }

    /// 单条转发某消息到群（NapCat 扩展）。
    pub async fn forward_group_single_msg(&self, group_id: i64, message_id: i64) -> Result<()> {
        self.fire(
            "forward_group_single_msg",
            json!({"group_id": group_id, "message_id": message_id}),
        )
        .await
    }

    /// 好友历史消息（NapCat 扩展）。`message_seq` 为起始序号，`None` 从最新开始。
    pub async fn get_friend_msg_history(
        &self,
        user_id: i64,
        message_seq: Option<i64>,
        count: i64,
    ) -> Result<Value> {
        self.query(
            "get_friend_msg_history",
            json!({"user_id": user_id, "message_seq": message_seq.unwrap_or(0), "count": count}),
        )
        .await
    }

    /// 群历史消息（NapCat 扩展）。
    pub async fn get_group_msg_history(
        &self,
        group_id: i64,
        message_seq: Option<i64>,
        count: i64,
    ) -> Result<Value> {
        self.query(
            "get_group_msg_history",
            json!({"group_id": group_id, "message_seq": message_seq.unwrap_or(0), "count": count}),
        )
        .await
    }

    /// 最近会话列表（NapCat 扩展）。
    pub async fn get_recent_contact(&self, count: i64) -> Result<Vec<Value>> {
        self.query_list("get_recent_contact", json!({"count": count}))
            .await
    }

    // ── 表情回应与已读（NapCat 扩展） ──

    /// 给消息添加表情回应。`emoji_id` 如 "76"（赞）。
    pub async fn set_msg_emoji_like(&self, message_id: i64, emoji_id: &str) -> Result<()> {
        self.fire(
            "set_msg_emoji_like",
            json!({"message_id": message_id, "emoji_id": emoji_id}),
        )
        .await
    }

    /// 标记群消息已读（消除群聊未读红点）。
    pub async fn mark_group_msg_as_read(&self, group_id: i64) -> Result<()> {
        self.fire("mark_group_msg_as_read", json!({"group_id": group_id}))
            .await
    }

    /// 标记私聊已读。
    pub async fn mark_private_msg_as_read(&self, user_id: i64) -> Result<()> {
        self.fire("mark_private_msg_as_read", json!({"user_id": user_id}))
            .await
    }

    /// 全部标记已读。
    pub async fn mark_all_as_read(&self) -> Result<()> {
        self.fire("_mark_all_as_read", json!({})).await
    }

    // ── 戳一戳（NapCat 扩展） ──

    /// 戳好友。
    pub async fn friend_poke(&self, user_id: i64) -> Result<()> {
        self.fire("friend_poke", json!({"user_id": user_id})).await
    }

    /// 在群里戳某人。
    pub async fn group_poke(&self, group_id: i64, user_id: i64) -> Result<()> {
        self.fire(
            "group_poke",
            json!({"group_id": group_id, "user_id": user_id}),
        )
        .await
    }

    // ── 精华消息（go-cqhttp 扩展，NapCat 支持） ──

    /// 设置精华消息。
    pub async fn set_essence_msg(&self, message_id: i64) -> Result<()> {
        self.fire("set_essence_msg", json!({"message_id": message_id}))
            .await
    }

    /// 移除精华消息。
    pub async fn delete_essence_msg(&self, message_id: i64) -> Result<()> {
        self.fire("delete_essence_msg", json!({"message_id": message_id}))
            .await
    }

    /// 获取群精华消息列表。
    pub async fn get_essence_msg_list(&self, group_id: i64) -> Result<Vec<Value>> {
        self.query_list("get_essence_msg_list", json!({"group_id": group_id}))
            .await
    }

    // ── 文件（NapCat / go-cqhttp 扩展） ──

    /// 按 file_id 取文件本地路径或下载 URL。收文件消息后用。
    pub async fn get_file(&self, file_id: impl Into<String>) -> Result<Value> {
        self.query("get_file", json!({"file_id": file_id.into()}))
            .await
    }

    /// 上传群文件。`folder_id` 为空时传到根目录。
    pub async fn upload_group_file(
        &self,
        group_id: i64,
        file: impl Into<String>,
        name: impl Into<String>,
        folder_id: Option<String>,
    ) -> Result<()> {
        let mut params = json!({"group_id": group_id, "file": file.into(), "name": name.into()});
        if let Some(folder) = folder_id {
            params["folder"] = json!(folder);
        }
        self.fire("upload_group_file", params).await
    }

    /// 上传私聊文件。
    pub async fn upload_private_file(
        &self,
        user_id: i64,
        file: impl Into<String>,
        name: impl Into<String>,
    ) -> Result<()> {
        self.fire(
            "upload_private_file",
            json!({"user_id": user_id, "file": file.into(), "name": name.into()}),
        )
        .await
    }

    /// 群文件根目录列表。
    pub async fn get_group_root_files(&self, group_id: i64) -> Result<Value> {
        self.query("get_group_root_files", json!({"group_id": group_id}))
            .await
    }

    /// 群文件子目录列表。
    pub async fn get_group_files_by_folder(
        &self,
        group_id: i64,
        folder_id: impl Into<String>,
    ) -> Result<Value> {
        self.query(
            "get_group_files_by_folder",
            json!({"group_id": group_id, "folder_id": folder_id.into()}),
        )
        .await
    }

    /// 群文件下载直链。`bus_id` 来自文件列表条目。
    pub async fn get_group_file_url(
        &self,
        group_id: i64,
        file_id: impl Into<String>,
        bus_id: i64,
    ) -> Result<Value> {
        self.query(
            "get_group_file_url",
            json!({"group_id": group_id, "file_id": file_id.into(), "busid": bus_id}),
        )
        .await
    }

    /// 创建群文件夹。
    pub async fn create_group_file_folder(
        &self,
        group_id: i64,
        name: impl Into<String>,
    ) -> Result<()> {
        self.fire(
            "create_group_file_folder",
            json!({"group_id": group_id, "name": name.into()}),
        )
        .await
    }

    /// 移动群文件到目标目录。
    pub async fn move_group_file(
        &self,
        group_id: i64,
        file_id: impl Into<String>,
        target_dir: impl Into<String>,
    ) -> Result<()> {
        self.fire(
            "move_group_file",
            json!({"group_id": group_id, "file_id": file_id.into(), "target_dir": target_dir.into()}),
        )
        .await
    }

    /// 删除群文件。
    pub async fn delete_group_file(
        &self,
        group_id: i64,
        file_id: impl Into<String>,
        bus_id: i64,
    ) -> Result<()> {
        self.fire(
            "delete_group_file",
            json!({"group_id": group_id, "file_id": file_id.into(), "busid": bus_id}),
        )
        .await
    }

    // ── 群管理（标准 v11 / go-cqhttp 扩展） ──

    /// 全员禁言开关。
    pub async fn set_group_whole_ban(&self, group_id: i64, enable: bool) -> Result<()> {
        self.fire(
            "set_group_whole_ban",
            json!({"group_id": group_id, "enable": enable}),
        )
        .await
    }

    /// 设置群名。
    pub async fn set_group_name(&self, group_id: i64, group_name: impl Into<String>) -> Result<()> {
        self.fire(
            "set_group_name",
            json!({"group_id": group_id, "group_name": group_name.into()}),
        )
        .await
    }

    /// 禁言匿名成员（标准 v11；NapCat 因 NTQQ 无匿名聊天而不支持，
    /// `anonymous_flag` 来自匿名消息事件）。
    pub async fn set_group_anonymous_ban(
        &self,
        group_id: i64,
        anonymous_flag: impl Into<String>,
        duration_secs: i32,
    ) -> Result<()> {
        self.fire(
            "set_group_anonymous_ban",
            json!({
                "group_id": group_id,
                "anonymous_flag": anonymous_flag.into(),
                "duration": duration_secs
            }),
        )
        .await
    }

    /// 开关群匿名聊天（标准 v11；NapCat 不支持，同上）。
    pub async fn set_group_anonymous(&self, group_id: i64, enable: bool) -> Result<()> {
        self.fire(
            "set_group_anonymous",
            json!({"group_id": group_id, "enable": enable}),
        )
        .await
    }

    /// 设置群成员专属头衔（群主权限）。
    pub async fn set_group_special_title(
        &self,
        group_id: i64,
        user_id: i64,
        special_title: impl Into<String>,
    ) -> Result<()> {
        self.fire(
            "set_group_special_title",
            json!({
                "group_id": group_id,
                "user_id": user_id,
                "special_title": special_title.into()
            }),
        )
        .await
    }

    /// 群荣誉信息。`honor_type`：talkative/performer/legend/strong_newbie/emotion/all。
    pub async fn get_group_honor_info(&self, group_id: i64, honor_type: &str) -> Result<Value> {
        self.query(
            "get_group_honor_info",
            json!({"group_id": group_id, "type": honor_type}),
        )
        .await
    }

    /// 本群剩余 @全体成员 次数（群发前先查配额）。
    pub async fn get_group_at_all_remain(&self, group_id: i64) -> Result<Value> {
        self.query("get_group_at_all_remain", json!({"group_id": group_id}))
            .await
    }

    /// 群信息。
    pub async fn get_group_info(&self, group_id: i64, no_cache: bool) -> Result<Value> {
        self.query(
            "get_group_info",
            json!({"group_id": group_id, "no_cache": no_cache}),
        )
        .await
    }

    /// 群成员列表。
    pub async fn get_group_member_list(&self, group_id: i64) -> Result<Vec<Value>> {
        self.query_list("get_group_member_list", json!({"group_id": group_id}))
            .await
    }

    /// 陌生人信息。
    pub async fn get_stranger_info(&self, user_id: i64) -> Result<Value> {
        self.query("get_stranger_info", json!({"user_id": user_id}))
            .await
    }

    /// 登录号信息。
    pub async fn get_login_info(&self) -> Result<Value> {
        self.query("get_login_info", json!({})).await
    }

    /// 实现版本信息。
    pub async fn get_version_info(&self) -> Result<Value> {
        self.query("get_version_info", json!({})).await
    }

    /// 运行状态。
    pub async fn get_status(&self) -> Result<Value> {
        self.query("get_status", json!({})).await
    }

    /// 能否发图。
    pub async fn can_send_image(&self) -> Result<bool> {
        Ok(self
            .query("can_send_image", json!({}))
            .await?
            .get("yes")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// 能否发语音。
    pub async fn can_send_record(&self) -> Result<bool> {
        Ok(self
            .query("can_send_record", json!({}))
            .await?
            .get("yes")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// 处理加好友请求（OneBot v11 标准 `set_friend_add_request`）。
    pub async fn set_friend_add_request(
        &self,
        flag: impl Into<String>,
        approve: bool,
        remark: Option<&str>,
    ) -> Result<()> {
        let mut params = json!({
            "flag": flag.into(),
            "approve": approve,
        });
        if let Some(remark) = remark
            && let Some(obj) = params.as_object_mut()
        {
            obj.insert("remark".into(), json!(remark));
        }
        self.fire("set_friend_add_request", params).await
    }

    /// 处理加群请求/邀请（兼容 OneBot v11 与 QQ 官方 `set_group_add_request`）。
    ///
    /// `sub_type` 通常为 `"add"`（加群申请）或 `"invite"`（邀请入群）；拒绝时可通过 `reason` 附带理由。
    pub async fn set_group_add_request(
        &self,
        flag: impl Into<String>,
        sub_type: &str,
        approve: bool,
        reason: Option<&str>,
    ) -> Result<()> {
        let mut params = json!({
            "flag": flag.into(),
            "sub_type": sub_type,
            "approve": approve,
        });
        if let Some(reason) = reason
            && let Some(obj) = params.as_object_mut()
        {
            obj.insert("reason".into(), json!(reason));
        }
        self.fire("set_group_add_request", params).await
    }

    /// 重启实现（延迟毫秒数，如 `2000`）。断开连接属预期行为。
    pub async fn set_restart(&self, delay_ms: i32) -> Result<()> {
        self.fire("set_restart", json!({"delay": delay_ms})).await
    }

    /// 清理缓存。
    pub async fn clean_cache(&self) -> Result<()> {
        self.fire("clean_cache", json!({})).await
    }

    /// 官方 QQ 机器人的 UIN 号段范围（用于识别消息是否来自官方机器人）。
    pub async fn get_robot_uin_range(&self) -> Result<Value> {
        self.query("get_robot_uin_range", json!({})).await
    }

    /// 设置机器人自身头像。
    pub async fn set_qq_avatar(&self, file: impl Into<String>) -> Result<()> {
        self.fire("set_qq_avatar", json!({"file": file.into()}))
            .await
    }
}

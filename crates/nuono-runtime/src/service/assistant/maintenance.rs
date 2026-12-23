//! 助手媒体提取、隐私屏障等待、维护中断与回复重投辅助逻辑。

use nuono_app::{agent::companion_scope_key, assistant::TurnStatus};
use nuono_domain::MessageSegment;

use super::{Assistant, PlatformDelivery, Turn};
use crate::core::event_kernel::RuntimeEventContext;
use crate::error::{NuonoError, Result};

/// 从网页对话或私聊事件中提取图片（支持公网 HTTP(S) 链接与宿主验证后的 `data:image/...;base64,...` 内联图，最多 4 张）。
pub(super) fn extract_event_images(ctx: &RuntimeEventContext<'_>) -> Vec<String> {
    const MAX_EVENT_IMAGES: usize = 4;
    let is_supported = |raw: &str| {
        let trimmed = raw.trim();
        trimmed.starts_with("data:image/")
            || trimmed.starts_with("https://")
            || trimmed.starts_with("http://")
    };
    let mut images = Vec::new();
    if let Some(message) = ctx.domain_event.as_ref().and_then(|event| event.message()) {
        for segment in &message.segments {
            if let MessageSegment::Image { source, .. } = segment {
                let raw = source.as_str().trim();
                if is_supported(raw) && !images.iter().any(|existing| existing == raw) {
                    images.push(raw.to_owned());
                    if images.len() == MAX_EVENT_IMAGES {
                        return images;
                    }
                }
            }
        }
        return images;
    }
    if let Some(segments) = ctx
        .event
        .get("message")
        .and_then(serde_json::Value::as_array)
    {
        for segment in segments {
            if segment.get("type").and_then(serde_json::Value::as_str) != Some("image") {
                continue;
            }
            let raw = segment
                .get("data")
                .and_then(|data| {
                    data.get("url")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| data.get("file").and_then(serde_json::Value::as_str))
                })
                .map(str::trim)
                .unwrap_or_default();
            if is_supported(raw) && !images.iter().any(|existing| existing == raw) {
                images.push(raw.to_owned());
                if images.len() == MAX_EVENT_IMAGES {
                    break;
                }
            }
        }
    }
    images
}

/// 若消息以 `/ai` 开头（不区分大小写且后跟空白或结束），返回去掉前缀后的正文。
pub(super) fn strip_ai_prefix(text: &str) -> Option<&str> {
    let prefix = text.get(..3)?;
    if !prefix.eq_ignore_ascii_case("/ai") {
        return None;
    }
    let rest = &text[3..];
    if rest.is_empty() {
        Some("")
    } else if rest.chars().next().is_some_and(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

impl Assistant {
    // 前端轮询页面视图时，可能正好遇上正在执行的控制轮次或显式隐私清理任务。
    // 此处等待该后台清理协程完成而不提前暴露隐私屏障后的数据；若清理异常中断或失败，则保持屏障拦截状态，要求显式重试清理。
    pub(super) async fn wait_for_privacy_ready(&self, account_id: i64) -> Result<()> {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while self.privacy_blocked.contains(&account_id)
                && (self.busy.contains(&account_id) || self.deleting.contains(&account_id))
            {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await;
        self.ensure_privacy_ready(account_id)
    }

    pub(super) fn ensure_privacy_ready(&self, account_id: i64) -> Result<()> {
        if self.privacy_blocked.contains(&account_id) {
            return Err(NuonoError::Conflict(
                "个人数据清理尚未完成，请重试清理后再聊天".into(),
            ));
        }
        Ok(())
    }

    /// 仅停止并排空当前账号的助手会话并清除个人数据，其他账号与群聊服务不受影响。
    pub async fn clear_personal_data(&self, account_id: i64, card_id: Option<&str>) -> Result<()> {
        // 一旦隐私删除日志（journal）持久化落盘，即使前端跳转页面或断开 HTTP 连接也不能中断删除流程；宿主在停机时会等待该后台任务排空。
        let service = self.clone();
        let card_id = card_id.map(str::to_owned);
        let (completed, response) = tokio::sync::oneshot::channel();
        self.runtime
            .spawn_settling_reply(move |_stop| async move {
                let result = service
                    .clear_personal_data_inner(account_id, card_id.as_deref())
                    .await;
                let _ = completed.send(result);
            })
            .await?;
        response
            .await
            .map_err(|_| NuonoError::Conflict("个人数据清理结果尚未确认，请重试".into()))?
    }

    async fn clear_personal_data_inner(
        &self,
        account_id: i64,
        card_id: Option<&str>,
    ) -> Result<()> {
        use nuono_app::companion_data::{CompanionDeletion, DeletionKind};
        if !self.active_account(account_id).await? {
            return Err(NuonoError::PermissionDenied("请使用有效账号登录".into()));
        }
        if !self.deleting.insert(account_id) {
            return Err(NuonoError::Conflict("个人数据清理正在进行".into()));
        }
        let _deleting = Turn {
            busy: self.deleting.clone(),
            account_id,
        };
        // 准入控制在获取会话忙碌锁（busy guard）的前后都会检查隐私删除标志。
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while self.busy.contains(&account_id) {
                for id in self.db.running_assistant_turn_ids(account_id).await? {
                    let _ = self
                        .runtime
                        .cancel_run(&nuono_app::assistant::assistant_run_id(account_id, &id))
                        .await;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Ok::<_, NuonoError>(())
        })
        .await
        .map_err(|_| NuonoError::Conflict("当前回复仍在收尾，尚未清除，请稍后重试".into()))??;
        let scopes = if let Some(id) = card_id {
            self.db.companion_card(account_id, id).await?;
            vec![companion_scope_key(account_id, id)]
        } else {
            let mut scopes = self
                .db
                .list_companion_cards(account_id)
                .await?
                .iter()
                .map(|card| companion_scope_key(account_id, &card.id))
                .collect::<Vec<_>>();
            // 一并纳入引入角色卡机制之前的早期旧版个人会话作用域。
            scopes.push(nuono_app::agent::assistant_chat_key(account_id));
            scopes
        };
        let entry = CompanionDeletion {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: account_id,
            scope_keys: scopes,
            through: chrono::Utc::now(),
            kind: if card_id.is_some() {
                DeletionKind::Conversation
            } else {
                DeletionKind::All
            },
        };
        let retrying_incomplete_deletion = self.privacy_blocked.contains(&account_id);
        self.journal.append(&entry).await?;
        self.privacy_blocked.insert(account_id);
        if retrying_incomplete_deletion {
            // 补偿重放此前已写入删除日志但数据库提交未完成的残留操作；常规清理仅处理当前账号自身的日志条目，不会重放所有用户的历史记录。
            self.journal.replay(&self.db).await?;
        } else {
            self.db.apply_companion_deletion(&entry).await?;
        }
        self.privacy_blocked.remove(&account_id);
        Ok(())
    }
}

impl Assistant {
    pub(super) async fn interrupt_maintenance(&self, account_id: i64) -> Result<Option<Turn>> {
        if !self.maintenance.contains(&account_id) {
            return Ok(None);
        }
        if !self.foreground_waiting.insert(account_id) {
            return Err(NuonoError::Conflict(
                "正在接收上一条消息，请稍后发送".into(),
            ));
        }
        let guard = Turn {
            busy: self.foreground_waiting.clone(),
            account_id,
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while self.busy.contains(&account_id) {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| NuonoError::Conflict("后台整理仍在收尾，请稍后重试".into()))?;
        Ok(Some(guard))
    }

    pub(super) async fn redeliver_success(
        &self,
        account_id: i64,
        id: &str,
        key: &str,
        delivery: PlatformDelivery,
    ) -> Option<&'static str> {
        if self.ensure_privacy_ready(account_id).is_err() || self.deleting.contains(&account_id) {
            return Some("个人数据正在清理，暂时不能重投旧回复。");
        }
        let _waiting = match self.interrupt_maintenance(account_id).await {
            Ok(waiting) => waiting,
            Err(_) => return Some("助手正在回复，请稍后重试。"),
        };
        if !self.busy.insert(account_id) {
            return Some("助手正在回复，请稍后重试。");
        }
        let _guard = Turn {
            busy: self.busy.clone(),
            account_id,
        };
        if self.ensure_privacy_ready(account_id).is_err() || self.deleting.contains(&account_id) {
            return Some("个人数据正在清理，暂时不能重投旧回复。");
        }
        let receipt = self
            .db
            .assistant_turns(account_id)
            .await
            .ok()?
            .into_iter()
            .find(|turn| turn.id == id && turn.status == TurnStatus::Succeeded)?;
        // 上下文批次号（context_epoch）已切换时，旧上下文留下的历史归档记录绝不能作为新的 QQ 回复下发。
        if self.db.companion_epoch(&receipt.scope_key).await.ok() != Some(receipt.context_epoch) {
            return Some("这条回复属于已结束的上下文，请发送新的消息。");
        }
        self.deliver_receipt(account_id, &receipt, key, delivery)
            .await;
        None
    }
}

#[cfg(test)]
mod direct_sync_tests {
    use super::super::{is_direct_sync_identity, supports_direct_sync};
    use nuono_domain::{
        BotIdentity, ConversationRef, DomainEvent, DomainEventKind, DomainMessage, IdentityKind,
        IdentityRef, IdentityScheme, MessageSegment, Platform,
    };
    use serde_json::json;

    #[test]
    fn milky_direct_sync_identity_and_friend_message_rules() {
        assert!(is_direct_sync_identity("milky", ""));
        assert!(!is_direct_sync_identity("milky", "unexpected-ns"));
        assert!(is_direct_sync_identity("onebot", ""));
        assert!(is_direct_sync_identity("qq_official", "102000001"));
        assert!(!is_direct_sync_identity("qq_official", ""));

        let milky = Platform::parse("milky");
        let bot = BotIdentity::new(
            "milky-main",
            IdentityRef::new(
                milky.clone(),
                IdentityKind::Bot,
                IdentityScheme::Native,
                "100001",
                None::<String>,
            )
            .unwrap(),
            None,
        )
        .unwrap();
        let sender = IdentityRef::new(
            milky,
            IdentityKind::User,
            IdentityScheme::Native,
            "200002",
            None::<String>,
        )
        .unwrap();
        let now = chrono::Utc::now();
        let friend_msg = DomainMessage::new(
            "friend:200002:10",
            vec![MessageSegment::text("你好")],
            sender.clone(),
            json!({"message_scene": "friend", "peer_id": 200002, "message_seq": 10}),
        )
        .unwrap();
        let friend_event = DomainEvent::new(
            "friend:200002:10",
            now,
            now,
            bot.clone(),
            Some(sender.clone()),
            Some(ConversationRef::direct(sender.clone(), None).unwrap()),
            DomainEventKind::Message(friend_msg.clone()),
            json!({}),
        )
        .unwrap();
        assert!(supports_direct_sync(&friend_event, &friend_msg));

        let temp_msg = DomainMessage::new(
            "temp:200002:11",
            vec![MessageSegment::text("临时会话")],
            sender.clone(),
            json!({"message_scene": "temp", "peer_id": 200002, "message_seq": 11}),
        )
        .unwrap();
        let temp_event = DomainEvent::new(
            "temp:200002:11",
            now,
            now,
            bot,
            Some(sender.clone()),
            Some(ConversationRef::direct(sender, None).unwrap()),
            DomainEventKind::Message(temp_msg.clone()),
            json!({}),
        )
        .unwrap();
        assert!(!supports_direct_sync(&temp_event, &temp_msg));
    }
}

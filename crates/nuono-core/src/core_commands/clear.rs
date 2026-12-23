//! 清空当前群聊或私聊会话的 AI 上下文与滚动摘要（保留长期记忆）。

use super::{CoreCommands, localized, record_outcome};
use crate::core::event_kernel::RuntimeEventContext;

/// 判断当前事件是否属于私聊会话；私聊允许用户直接清空自己的对话上下文。
pub(super) fn is_private_session(ctx: &RuntimeEventContext<'_>) -> bool {
    if let Some(domain) = &ctx.domain_event {
        return matches!(
            domain.conversation,
            Some(crate::domain::ConversationRef::Direct { .. }) | None
        );
    }
    ctx.event
        .get("message_type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| kind == "private")
}

pub(super) async fn handle(commands: &CoreCommands, ctx: &RuntimeEventContext<'_>) {
    let locale = ctx.locale.locale;
    let Some(db) = commands.db.as_ref() else {
        record_outcome(ctx, "clear", "unavailable");
        ctx.send_reply_text(
            localized(
                locale,
                "当前数据库未就绪，暂时无法清空对话上下文。",
                "Database is unavailable; cannot clear conversation context right now.",
                "データベースが利用できないため、会話コンテキストをクリアできません。",
                "데이터베이스를 사용할 수 없어 대화 컨텍스트를 비울 수 없습니다.",
            ),
            "CoreCommands",
        )
        .await;
        return;
    };

    let session_id = ctx
        .domain_event
        .as_ref()
        .and_then(nuono_app::agent::AgentContext::from_domain_event)
        .or_else(|| nuono_app::agent::AgentContext::from_runtime_event(ctx.bot_id, &ctx.event))
        .map(|agent_ctx| agent_ctx.session_id());

    let Some(session_id) = session_id else {
        record_outcome(ctx, "clear", "invalid_session");
        ctx.send_reply_text(
            localized(
                locale,
                "无法识别当前会话，未执行清空。",
                "Could not identify the current conversation session.",
                "現在の会話セッションを特定できませんでした。",
                "현재 대화 세션을 식별할 수 없습니다.",
            ),
            "CoreCommands",
        )
        .await;
        return;
    };

    match db.delete_ai_conversation_session(&session_id).await {
        Ok(()) => {
            record_outcome(ctx, "clear", "ok");
            ctx.send_reply_text(
                localized(
                    locale,
                    "已清空当前会话的 AI 上下文与滚动摘要，下一次对话将重新开始（长期记忆不受影响）。",
                    "Cleared the AI conversation context and rolling summary for this chat. Long-term memories remain intact.",
                    "このチャットの AI 会話コンテキストと要約をクリアしました（長期記憶は保持されます）。",
                    "현재 대화의 AI 컨텍스트와 요약을 비웠습니다. 장기 기억은 유지됩니다.",
                ),
                "CoreCommands",
            )
            .await;
        }
        Err(error) => {
            tracing::warn!(%error, %session_id, "清空 AI 会话上下文失败");
            record_outcome(ctx, "clear", "error");
            ctx.send_reply_text(
                localized(
                    locale,
                    "清空上下文失败，请稍后重试。",
                    "Failed to clear conversation context. Please try again later.",
                    "会話コンテキストのクリアに失敗しました。しばらくしてから再試行してください。",
                    "대화 컨텍스트를 비우지 못했습니다. 잠시 후 다시 시도하세요.",
                ),
                "CoreCommands",
            )
            .await;
        }
    }
}

use super::{UpdateAllService, UpdateProgressReporter, localized, record_outcome, restart};
use crate::core::event_kernel::RuntimeEventContext;
use crate::error::{NuonoError, Result};

pub(super) async fn handle(
    service: Option<&dyn UpdateAllService>,
    ctx: &RuntimeEventContext<'_>,
) -> Result<()> {
    let locale = ctx.locale.locale;
    let Some(service) = service else {
        record_outcome(ctx, "update_all", "unavailable");
        ctx.send_reply_text(
            localized(
                locale,
                "当前运行方式暂不支持在线全部更新。",
                "Online full update is not supported in the current runtime mode.",
                "現在の実行方式ではオンライン一括更新に対応していません。",
                "현재 실행 모드에서는 온라인 전체 업데이트를 지원하지 않습니다.",
            ),
            "CoreCommands",
        )
        .await;
        return Ok(());
    };
    let target = restart::reply_target(ctx);
    let reporter = UpdateProgressReporter::from_context(ctx);
    match service.start_update_all(reporter, target).await {
        Ok(message) => {
            record_outcome(ctx, "update_all", "started");
            ctx.send_reply_text(message, "CoreCommands").await;
            Ok(())
        }
        Err(error) => {
            record_outcome(ctx, "update_all", "failed");
            ctx.send_reply_text(
                localized(
                    locale,
                    &format!("无法执行全部更新：{error}"),
                    &format!("Unable to run full update: {error}"),
                    &format!("一括更新を開始できません：{error}"),
                    &format!("전체 업데이트를 시작할 수 없습니다: {error}"),
                ),
                "CoreCommands",
            )
            .await;
            Err(NuonoError::Internal(error))
        }
    }
}

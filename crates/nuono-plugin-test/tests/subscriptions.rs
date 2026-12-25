use nuono_plugin::prelude::*;
use nuono_plugin::{
    CursorMatch, DeliveryFailurePolicy, Event, RuntimeBotRoute, SubscriptionQuery,
    SubscriptionRequest, SubscriptionTarget,
};
use nuono_plugin_test::{TestBot, TestHost};
use serde_json::json;

struct DummyPlugin(&'static str);

#[async_trait]
impl Plugin for DummyPlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new(self.0, "1.0.0", "订阅测试插件")
    }

    async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        Ok(MountedPlugin::new())
    }
}

#[test]
fn event_targets_preserve_opaque_ids_and_reject_incomplete_events() {
    let route = RuntimeBotRoute::new("discord", "east-instance", "bot-999999999999999999999");
    for (kind, fields) in [
        ("private", json!({"user_id": "user-openid"})),
        ("group", json!({"group_id": "999999999999999999999"})),
        (
            "channel",
            json!({"channel_id": "channel-openid", "guild_id": "guild-openid"}),
        ),
    ] {
        let mut event = fields;
        event["route"] = json!(route);
        event["message_type"] = json!(kind);
        let target = Event::new(&event).message_target().unwrap();
        assert_eq!(target.route, route);
        assert_eq!(serde_json::to_value(&target).unwrap()["kind"]["type"], kind);
        event.as_object_mut().unwrap().remove("route");
        assert!(Event::new(&event).message_target().is_err());
    }
    for event in [
        json!({"route": route}),
        json!({"route": route, "message_type": "private"}),
        json!({"route": route, "message_type": "notice", "user_id": "u"}),
    ] {
        assert!(Event::new(&event).message_target().is_err());
    }
}

#[tokio::test]
async fn subscriptions_survive_recreation_keep_plugin_isolation_and_route_sends() {
    let host = TestHost::with_sqlite().await.unwrap();
    let mounted_a = host
        .mount(&DummyPlugin("weather"), json!({}))
        .await
        .unwrap();
    let mounted_b = host.mount(&DummyPlugin("other"), json!({})).await.unwrap();
    let a = mounted_a.context().subscriptions().clone();
    let b = mounted_b.context().subscriptions().clone();

    let route_east = RuntimeBotRoute::new("qq_official", "qq-east", "bot-east");
    let route_west = RuntimeBotRoute::new("qq_official", "qq-west", "bot-west");
    let group_ev_east = json!({
        "route": route_east,
        "message_type": "group",
        "group_id": "group-openid-1",
        "user_id": "member-1"
    });
    let group_ev_west = json!({
        "route": route_west,
        "message_type": "group",
        "group_id": "group-openid-1",
        "user_id": "member-1"
    });

    // 同群不同 Bot 重复订阅：幂等原位更新、不产生重复行。
    let first = a
        .subscribe_group("daily", &Event::new(&group_ev_east), json!({"city":"杭州"}))
        .await
        .unwrap();
    let updated = a
        .subscribe_group("daily", &Event::new(&group_ev_west), json!({"city":"北京"}))
        .await
        .unwrap();
    assert_eq!(first.id, updated.id);
    assert_eq!(updated.revision, first.revision + 1);
    assert_eq!(updated.data["city"], "北京");

    // 跨插件隔离：other 既看不到 weather 的订阅，也无法按 ID 删除或暂停。
    assert!(b.deliverable("daily").await.unwrap().is_empty());
    assert!(!b.remove_by_id(updated.id).await.unwrap());
    assert!(b.pause(updated.id, None).await.unwrap().is_none());

    // 空主题名必须拒绝。
    let bad_target = SubscriptionTarget::group("qq_official", "", "group-openid-1");
    assert!(
        a.subscribe(SubscriptionRequest::for_group("", bad_target).unwrap())
            .await
            .is_err()
    );

    // 并发重复订阅同一群必须保留唯一记录。
    let ev_east = Event::new(&group_ev_east);
    let ev_west = Event::new(&group_ev_west);
    let (r1, r2) = tokio::join!(
        a.subscribe_group("concurrent", &ev_east, 1),
        a.subscribe_group("concurrent", &ev_west, 2)
    );
    r1.unwrap();
    r2.unwrap();
    assert_eq!(a.deliverable("concurrent").await.unwrap().len(), 1);
    assert!(
        a.unsubscribe_group("concurrent", &Event::new(&group_ev_east))
            .await
            .unwrap()
    );

    // 重新构造上下文后订阅依然持久存在，并可结合在线路由投递与推进游标。
    let restored_ctx = host.context("weather", json!({})).unwrap();
    let restored = restored_ctx.subscriptions();
    let records = restored.deliverable("daily").await.unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.data["city"], "北京");

    let mut test = TestBot::new();
    test.connect_route(route_west.clone());
    test.push_reply(json!({"message_ids":["receipt-1"], "raw":{}}));
    assert_eq!(
        record
            .send(test.bot(), "今日天气")
            .await
            .unwrap()
            .message_ids,
        ["receipt-1"]
    );
    assert_eq!(
        test.actions()[0]["params"]["group_openid"],
        "group-openid-1"
    );

    // CAS 游标推进与失败熔断。
    assert!(
        restored
            .mark_delivered(
                record.id,
                record.revision,
                CursorMatch::Unset,
                Some("2026-12-24")
            )
            .await
            .unwrap()
    );
    let failed = restored
        .mark_failed(
            record.id,
            record.revision,
            "目标群拒绝消息",
            DeliveryFailurePolicy::pause_immediately("发送被拒"),
        )
        .await
        .unwrap();
    assert!(failed.updated && failed.auto_paused);
    assert!(restored.deliverable("daily").await.unwrap().is_empty());
    assert_eq!(
        restored
            .list_all(SubscriptionQuery::for_topic("daily"))
            .await
            .unwrap()
            .len(),
        1
    );
    let resumed = restored.resume(record.id).await.unwrap().unwrap();
    assert!(resumed.enabled);

    // 退订幂等性。
    assert!(
        restored
            .unsubscribe_group("daily", &Event::new(&group_ev_east))
            .await
            .unwrap()
    );
    assert!(
        !restored
            .unsubscribe_group("daily", &Event::new(&group_ev_east))
            .await
            .unwrap()
    );
    assert!(restored.deliverable("daily").await.unwrap().is_empty());

    restored_ctx.tasks().shutdown().await;
    mounted_a.shutdown().await.unwrap();
    mounted_b.shutdown().await.unwrap();
    host.shutdown().await.unwrap();
}

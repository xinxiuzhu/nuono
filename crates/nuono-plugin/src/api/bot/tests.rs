use super::{Bot, MessageContext};
use crate::api::waiter::WaitManager;
use crate::core::event_bus::EventBus;
use crate::core::event_kernel::RuntimeActionSink;
use crate::core::onebot_client::ApiClient;
use crate::core::{HostLogLevel, RuntimeActionRouter, RuntimeBotRoute};
use crate::error::Result;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tracing::field::{Field, Visit};
use tracing_subscriber::{Layer, layer::Context, prelude::*};

#[test]
fn into_json_matches_to_json_for_every_variant() {
    use crate::api::MessageSegment;
    use crate::api::bot::SendableMessage;

    let cases = vec![
        SendableMessage::Text("纯文本".into()),
        SendableMessage::Segment(MessageSegment::image("base64://AAAA")),
        SendableMessage::Segment(MessageSegment::image_with_url(
            "base64://AAAA",
            "https://example.test/a.png",
        )),
        SendableMessage::Segment(MessageSegment::video("url://example")),
        SendableMessage::Segment(MessageSegment::Record {
            file: "file:///tmp/a.mp3".into(),
            url: Some("https://example.test/a.mp3".into()),
            magic: Some(true),
        }),
        SendableMessage::Segment(MessageSegment::file("/tmp/a.bin", "a.bin")),
        SendableMessage::Segment(MessageSegment::at_all()),
        SendableMessage::Segments(vec![
            MessageSegment::text("标题"),
            MessageSegment::record("file:///tmp/a.mp3"),
        ]),
        SendableMessage::Json(
            serde_json::json!([{"type":"video","data":{"file":"base64://AAAA"}}]).to_string(),
        ),
        SendableMessage::Json("[not json]".into()),
    ];
    for message in cases {
        let expected = message.to_json();
        let owned = message.into_json();
        assert_eq!(expected, owned);
    }
}

#[derive(Default)]
struct HostLogVisitor {
    plugin_target: String,
    message: String,
    fields: String,
}

impl Visit for HostLogVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "plugin_target" => self.plugin_target = format!("{value:?}").trim_matches('"').into(),
            "message" => self.message = format!("{value:?}").trim_matches('"').into(),
            "fields_json" => self.fields = format!("{value:?}"),
            _ => {}
        }
    }
}

struct HostLogCapture(Arc<Mutex<Vec<(tracing::Level, HostLogVisitor)>>>);

impl<S> Layer<S> for HostLogCapture
where
    S: tracing::Subscriber,
{
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        if event.metadata().target() != "nuono_plugin::host_log" {
            return;
        }
        let mut visitor = HostLogVisitor::default();
        event.record(&mut visitor);
        self.0
            .lock()
            .unwrap()
            .push((*event.metadata().level(), visitor));
    }
}

struct QueryActionSink;

/// 记录每次 fire 出去的 action 名与参数，用于钉死参数形状。
struct CaptureSink(Arc<Mutex<Vec<Value>>>);

#[async_trait::async_trait]
impl RuntimeActionSink for CaptureSink {
    async fn send_action(&self, action: Value) -> Result<()> {
        self.0.lock().unwrap().push(action);
        Ok(())
    }

    async fn call_action(&self, action: Value) -> Result<Value> {
        self.0.lock().unwrap().push(action);
        Ok(Value::Null)
    }
}

fn captured(sent: &Arc<Mutex<Vec<Value>>>) -> Vec<Value> {
    std::mem::take(&mut *sent.lock().unwrap())
}

#[async_trait::async_trait]
impl RuntimeActionSink for QueryActionSink {
    async fn send_action(&self, _action: Value) -> Result<()> {
        Ok(())
    }

    async fn call_action(&self, action: Value) -> Result<Value> {
        Ok(match action["action"].as_str().unwrap_or_default() {
            "get_group_member_info" => serde_json::json!({"user_id": 2}),
            "get_friend_list" => serde_json::json!([{"user_id": 2}]),
            "get_group_list" => serde_json::json!([{"group_id": 1}]),
            _ => Value::Null,
        })
    }
}

fn test_bot(action_sink: Option<Arc<dyn RuntimeActionSink>>) -> Bot {
    Bot::new(
        123456,
        Arc::new(EventBus::new()),
        Arc::new(WaitManager::new()),
        Arc::new(ApiClient::new()),
        None,
        action_sink,
    )
}

fn qq_context(message_type: &str) -> MessageContext {
    MessageContext::from_onebot_json(&serde_json::json!({
        "post_type": "message",
        "self_id": 123456,
        "user_id": "member-openid",
        "group_id": (message_type == "group").then_some("group-openid"),
        "message_id": "msg-1",
        "message_type": message_type,
        "raw_message": "hello",
        "openid": "member-openid",
        "group_openid": (message_type == "group").then_some("group-openid"),
        "event_id": "event-1",
        "qq_target_type": if message_type == "group" { "group" } else { "c2c" }
    }))
    .expect("message context")
}

#[tokio::test]
async fn prepared_reply_event_keeps_immediate_reply_locale_and_native_ids() {
    use crate::api::waiter::WaitEvent;
    use crate::{Locale, LocaleContext, LocaleSource};
    use std::time::Duration;

    let mut bot = test_bot(None).with_wait_owner("DemoPlugin", None);
    bot.set_current_message(qq_context("group"));
    let registration = bot
        .prepare_reply_event_wait(
            Duration::from_secs(1),
            crate::api::waiter::ReplyWaitMode::Multiple,
        )
        .unwrap();
    let snapshot = registration.snapshot().clone();
    assert_eq!(snapshot.session_id, "123456:group-openid:member-openid");
    assert_eq!(snapshot.scope.plugin_name.as_deref(), Some("DemoPlugin"));
    assert_eq!(snapshot.scope.user_id, "member-openid");
    assert_eq!(snapshot.scope.group_id.as_deref(), Some("group-openid"));
    assert!(snapshot.scope.multiply);
    let locale = LocaleContext {
        locale: Locale::Ko,
        source: LocaleSource::User,
    };
    let raw = json!({
        "user_id":"member-openid", "group_id":"group-openid",
        "message_id":"opaque-reply", "raw_message":"[图片]",
        "message":[{"type":"image","data":{"file":"file_id:card"}}]
    });
    // 在接收端 Future 被首次 poll 之前，用户回复可能在提示发出后立刻到达。
    assert!(bot.wait_manager.respond_with_context(
        &snapshot.session_id,
        WaitEvent {
            raw: raw.clone(),
            domain: None,
            locale
        }
    ));
    let reply = registration.receive(Duration::from_secs(1)).await.unwrap();
    assert_eq!(reply.event().locale_context(), locale);
    assert_eq!(reply.event().raw(), &raw);
    assert_eq!(
        reply.event().user_id_str().as_deref(),
        Some("member-openid")
    );
    assert_eq!(
        reply.event().message_id_str().as_deref(),
        Some("opaque-reply")
    );
    assert_eq!(bot.wait_manager.wait_count(), 0);
}

#[tokio::test]
async fn dropping_prepared_reply_event_cleans_only_its_generation() {
    use std::time::Duration;

    let mut bot = test_bot(None).with_wait_owner("DemoPlugin", None);
    bot.set_current_message(qq_context("group"));
    let previous = bot
        .prepare_reply_event_wait(
            Duration::from_secs(1),
            crate::api::waiter::ReplyWaitMode::Single,
        )
        .unwrap();
    let session = previous.snapshot().session_id.clone();
    let current = bot
        .prepare_reply_event_wait(
            Duration::from_secs(1),
            crate::api::waiter::ReplyWaitMode::Single,
        )
        .unwrap();
    let generation = current.snapshot().generation;
    drop(previous);
    assert_eq!(
        bot.wait_manager.snapshot(&session).unwrap().generation,
        generation
    );
    drop(current);
    assert!(!bot.wait_manager.has_wait(&session));
    assert_eq!(bot.wait_manager.wait_count(), 0);
}

#[test]
fn message_context_keeps_qq_reply_fields() {
    let context = qq_context("group");
    assert_eq!(context.self_id, 123456);
    assert_eq!(context.user_id, 0);
    assert_eq!(context.group_id, None);
    assert_eq!(context.reply_context["openid"], "member-openid");
    assert_eq!(context.reply_context["group_openid"], "group-openid");
    assert_eq!(context.reply_context["event_id"], "event-1");
}

#[test]
fn build_reply_api_call_uses_qq_native_targets() {
    let mut bot = test_bot(None);
    bot.set_current_message(qq_context("group"));
    let group: Value = serde_json::from_str(
        &bot.build_reply_api_call("pong".into())
            .expect("group reply"),
    )
    .expect("group action json");
    assert_eq!(group["params"]["group_id"], "group-openid");
    assert_eq!(group["params"]["openid"], "member-openid");
    assert_eq!(group["params"]["message_id"], "msg-1");

    bot.set_current_message(qq_context("private"));
    let private: Value = serde_json::from_str(
        &bot.build_reply_api_call("pong".into())
            .expect("private reply"),
    )
    .expect("private action json");
    assert_eq!(private["params"]["user_id"], "member-openid");
    assert_eq!(private["params"]["qq_target_type"], "c2c");
}

#[tokio::test]
async fn query_actions_use_runtime_sink_without_websocket() {
    let sink: Arc<dyn RuntimeActionSink> = Arc::new(QueryActionSink);
    let bot = test_bot(Some(sink));

    assert_eq!(bot.get_group_member_info(1, 2).await.unwrap()["user_id"], 2);
    assert_eq!(bot.get_friend_list().await.unwrap()[0]["user_id"], 2);
    assert_eq!(bot.get_group_list().await.unwrap()[0]["group_id"], 1);
}

/// 参数名核对自 NapCat 文档；错一个字段实现就会静默失败。
#[tokio::test]
async fn new_action_helpers_send_documented_param_shapes() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let bot = test_bot(Some(Arc::new(CaptureSink(sent.clone()))));

    bot.set_msg_emoji_like(-2147000001, "76").await.unwrap();
    bot.mark_group_msg_as_read(100).await.unwrap();
    bot.mark_private_msg_as_read(200).await.unwrap();
    bot.mark_all_as_read().await.unwrap();
    bot.friend_poke(300).await.unwrap();
    bot.group_poke(100, 300).await.unwrap();
    bot.set_group_whole_ban(100, true).await.unwrap();
    bot.set_essence_msg(-2147000002).await.unwrap();
    bot.get_file("file-abc").await.unwrap();
    bot.forward_group_single_msg(100, -2147000003)
        .await
        .unwrap();
    bot.set_qq_avatar("file:///tmp/a.jpg").await.unwrap();
    bot.get_forward_msg("fwd-99").await.unwrap();
    bot.set_friend_add_request("req-f", true, Some("好友备注"))
        .await
        .unwrap();
    bot.set_group_add_request("req-g", "add", false, Some("不符要求"))
        .await
        .unwrap();
    bot.set_restart(2000).await.unwrap();

    let sent = captured(&sent);
    let by_action = |name: &str| {
        sent.iter()
            .find(|a| a["action"] == name)
            .unwrap_or_else(|| panic!("action {name} not sent"))
            .clone()
    };
    assert_eq!(
        by_action("get_forward_msg")["params"],
        json!({"id": "fwd-99", "message_id": "fwd-99"})
    );
    assert_eq!(
        by_action("set_friend_add_request")["params"],
        json!({"flag": "req-f", "approve": true, "remark": "好友备注"})
    );
    assert_eq!(
        by_action("set_group_add_request")["params"],
        json!({"flag": "req-g", "sub_type": "add", "approve": false, "reason": "不符要求"})
    );
    assert_eq!(by_action("set_restart")["params"], json!({"delay": 2000}));
    assert_eq!(
        by_action("set_msg_emoji_like")["params"],
        json!({"message_id": -2147000001, "emoji_id": "76"})
    );
    assert_eq!(
        by_action("mark_group_msg_as_read")["params"],
        json!({"group_id": 100})
    );
    assert_eq!(by_action("_mark_all_as_read")["params"], json!({}));
    assert_eq!(
        by_action("group_poke")["params"],
        json!({"group_id": 100, "user_id": 300})
    );
    assert_eq!(
        by_action("set_group_whole_ban")["params"],
        json!({"group_id": 100, "enable": true})
    );
    assert_eq!(
        by_action("get_file")["params"],
        json!({"file_id": "file-abc"})
    );
    assert_eq!(
        by_action("set_qq_avatar")["params"],
        json!({"file": "file:///tmp/a.jpg"})
    );
}

#[tokio::test]
async fn group_file_and_history_helpers_match_napcat_fields() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let bot = test_bot(Some(Arc::new(CaptureSink(sent.clone()))));

    bot.get_group_file_url(100, "fid-1", 3).await.unwrap();
    bot.delete_group_file(100, "fid-1", 3).await.unwrap();
    bot.move_group_file(100, "fid-1", "/资料").await.unwrap();
    bot.create_group_file_folder(100, "资料").await.unwrap();
    bot.get_group_at_all_remain(100).await.unwrap();
    bot.get_friend_msg_history(9, None, 20).await.unwrap();
    bot.get_group_msg_history(100, Some(55), 10).await.unwrap();
    bot.upload_group_file(100, "file:///tmp/v.mp4", "v.mp4", Some("/资料".to_string()))
        .await
        .unwrap();
    bot.upload_private_file(9, "file:///tmp/v.mp4", "v.mp4")
        .await
        .unwrap();
    bot.set_group_anonymous_ban(100, "flag-x", 600)
        .await
        .unwrap();

    let sent = captured(&sent);
    let params_of = |name: &str| {
        sent.iter()
            .find(|a| a["action"] == name)
            .unwrap_or_else(|| panic!("action {name} not sent"))["params"]
            .clone()
    };
    // NapCat 的 busid 没有下划线，target_dir 而非 parent_id——照文档原样。
    assert_eq!(
        params_of("get_group_file_url"),
        json!({"group_id": 100, "file_id": "fid-1", "busid": 3})
    );
    assert_eq!(
        params_of("move_group_file"),
        json!({"group_id": 100, "file_id": "fid-1", "target_dir": "/资料"})
    );
    assert_eq!(
        params_of("upload_group_file"),
        json!({"group_id": 100, "file": "file:///tmp/v.mp4", "name": "v.mp4", "folder": "/资料"})
    );
    assert_eq!(
        params_of("get_group_msg_history"),
        json!({"group_id": 100, "message_seq": 55, "count": 10})
    );
    assert_eq!(
        params_of("set_group_anonymous_ban"),
        json!({"group_id": 100, "anonymous_flag": "flag-x", "duration": 600})
    );
}

#[tokio::test]
async fn forward_send_encodes_node_segments() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let bot = test_bot(Some(Arc::new(CaptureSink(sent.clone()))));

    let nodes = vec![
        crate::api::MessageSegment::node_with_info(
            "张三",
            10001,
            vec![crate::api::MessageSegment::text("第一条")],
        ),
        crate::api::MessageSegment::node(vec![
            crate::api::MessageSegment::at_all(),
            crate::api::MessageSegment::text("第二条"),
        ]),
    ];
    bot.send_group_forward_msg(100, &nodes).await.unwrap();

    let sent = captured(&sent);
    let params = &sent[0]["params"];
    assert_eq!(params["group_id"], 100);
    assert_eq!(params["messages"][0]["type"], "node");
    assert_eq!(params["messages"][0]["data"]["name"], "张三");
    assert_eq!(
        params["messages"][0]["data"]["content"][0]["data"]["text"],
        "第一条"
    );
    // 无署名节点省略 name/uin；嵌套 at_all 仍是 qq:"all"
    assert!(params["messages"][1]["data"].get("name").is_none());
    assert_eq!(
        params["messages"][1]["data"]["content"][0]["data"]["qq"],
        "all"
    );
}

#[test]
fn host_log_api_dispatches_all_levels_to_captured_host_subscriber() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(HostLogCapture(captured.clone()));
    let router =
        tracing::subscriber::with_default(subscriber, || Arc::new(RuntimeActionRouter::new()));
    let bot = test_bot(None).with_action_router(router);

    for level in [
        HostLogLevel::Trace,
        HostLogLevel::Debug,
        HostLogLevel::Info,
        HostLogLevel::Warn,
        HostLogLevel::Error,
    ] {
        bot.host_log(
            level,
            "plugin.test",
            format!("{level:?}"),
            serde_json::json!({"request_id": "req-1"}),
        )
        .unwrap();
    }

    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 5);
    assert_eq!(captured[0].0, tracing::Level::TRACE);
    assert_eq!(captured[1].0, tracing::Level::DEBUG);
    assert_eq!(captured[2].0, tracing::Level::INFO);
    assert_eq!(captured[3].0, tracing::Level::WARN);
    assert_eq!(captured[4].0, tracing::Level::ERROR);
    assert!(
        captured
            .iter()
            .all(|(_, event)| event.plugin_target == "plugin.test")
    );
    assert!(
        captured
            .iter()
            .all(|(_, event)| event.fields.contains("request_id"))
    );
    assert_eq!(captured[2].1.message, "Info");
}

#[test]
fn host_log_requires_router_capability() {
    let error = test_bot(None)
        .host_info("plugin.test", "message", Value::Null)
        .unwrap_err();
    assert!(matches!(
        error,
        crate::error::NuonoError::MessageChannelNotSet
    ));
}

#[tokio::test]
async fn routed_api_uses_exact_native_route_and_receipt() {
    let router = Arc::new(RuntimeActionRouter::new());
    let route = RuntimeBotRoute::new("qq_official", "instance-x", "app-id-x");
    router.register(route.clone(), Arc::new(QueryActionSink));
    let bot = test_bot(None).with_action_router(router);
    assert_eq!(bot.connected_routes().unwrap(), vec![route.clone()]);

    let value = bot
        .call_routed(
            &route,
            serde_json::json!({"action": "get_group_list", "params": {}}),
        )
        .await
        .unwrap();
    assert_eq!(value[0]["group_id"], 1);
    bot.notify_routed(
        &route,
        serde_json::json!({"action": "send_msg", "params": {}}),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_plugin_sends_keep_origin_across_host_runtime_dispatch() {
    struct OriginSink;
    #[async_trait::async_trait]
    impl RuntimeActionSink for OriginSink {
        async fn send_action(&self, _: Value) -> Result<()> {
            Ok(())
        }
        async fn call_action(&self, _: Value) -> Result<Value> {
            tokio::task::yield_now().await;
            Ok(json!({"plugin": crate::core::action_log::current_plugin()}))
        }
    }
    let router = Arc::new(RuntimeActionRouter::new());
    let route = RuntimeBotRoute::new("qq_official", "origin-test", "bot");
    router.register(route.clone(), Arc::new(OriginSink));
    let first = test_bot(None)
        .with_action_router(router.clone())
        .with_wait_owner("DemoPlugin", None);
    let second = test_bot(None)
        .with_action_router(router)
        .with_wait_owner("BetaPlugin", None);
    let action = json!({"action":"get_status","params":{}});
    let (a, b) = tokio::join!(
        first.call_routed(&route, action.clone()),
        second.call_routed(&route, action)
    );
    assert_eq!(a.unwrap()["plugin"], "DemoPlugin");
    assert_eq!(b.unwrap()["plugin"], "BetaPlugin");
    assert!(crate::core::action_log::current_plugin().is_none());
}

/// 主动发送：record 型 sink 记录 action 并返回精确 receipt。
struct RecordRoutedSink(Arc<Mutex<Vec<Value>>>, Value);

#[async_trait::async_trait]
impl RuntimeActionSink for RecordRoutedSink {
    async fn send_action(&self, action: Value) -> Result<()> {
        self.0.lock().unwrap().push(action);
        Ok(())
    }

    async fn call_action(&self, action: Value) -> Result<Value> {
        self.0.lock().unwrap().push(action);
        Ok(self.1.clone())
    }
}

fn routed_bot(route: crate::core::RuntimeBotRoute, reply: Value) -> (Bot, Arc<Mutex<Vec<Value>>>) {
    let router = Arc::new(RuntimeActionRouter::new());
    let sent = Arc::new(Mutex::new(Vec::new()));
    router.register(route, Arc::new(RecordRoutedSink(sent.clone(), reply)));
    let bot = test_bot(None).with_action_router(router);
    (bot, sent)
}

#[tokio::test]
async fn native_send_preserves_scope_and_qq_alias_and_rejects_group_actor_before_dispatch() {
    use crate::domain::{DeliveryTarget, IdentityKind, IdentityRef, IdentityScheme, Platform};
    let route = RuntimeBotRoute::new("qq", "instance-x", "app-id-x");
    let (bot, sent) = routed_bot(
        route.clone(),
        json!({"message_id":"000001","raw":{"ok":true}}),
    );
    let actor = |namespace: &str| {
        DeliveryTarget::actor(
            IdentityRef::new(
                Platform::QqOfficial,
                IdentityKind::User,
                IdentityScheme::OpenId,
                "same-opaque",
                Some(namespace),
            )
            .unwrap(),
        )
        .unwrap()
    };
    let receipt = bot
        .send_native_routed(&route, &actor("app-id-x"), "hi")
        .await
        .unwrap();
    assert_eq!(receipt.message_ids, ["000001"]);
    assert_eq!(receipt.raw, json!({"ok":true}));
    bot.send_native_routed_notify(&route, &actor("app-id-x"), "notify")
        .await
        .unwrap();
    for namespace in [
        "app-id-y",
        "app-id-x/groups/group-a",
        "app-id-x/groups/group-b",
    ] {
        assert!(
            bot.send_native_routed(&route, &actor(namespace), "wrong")
                .await
                .is_err()
        );
        assert!(
            bot.send_native_routed_notify(&route, &actor(namespace), "wrong")
                .await
                .is_err()
        );
    }
    assert_eq!(sent.lock().unwrap().len(), 2);
    assert_eq!(sent.lock().unwrap()[0]["params"]["openid"], "same-opaque");
}

#[tokio::test]
async fn send_routed_builds_canonical_action_and_returns_receipt() {
    use crate::api::routed::RuntimeMessageTarget;
    let route = crate::core::RuntimeBotRoute::new("qq_official", "instance-x", "app-id-x");
    let (bot, sent) = routed_bot(
        route.clone(),
        serde_json::json!({
            "message_ids": ["msg-1", "msg-2"],
            "raw": {"native": "payload"}
        }),
    );

    let receipt = bot
        .send_routed(&RuntimeMessageTarget::private(route, "member-openid"), "hi")
        .await
        .unwrap();

    // receipt 保留精确字符串 message IDs 与 raw。
    assert_eq!(
        receipt.message_ids,
        vec!["msg-1".to_string(), "msg-2".to_string()]
    );
    assert_eq!(receipt.raw, serde_json::json!({"native": "payload"}));

    // 记录的是框架规范的 send_msg action，含平台可解析的目标键。
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["action"], "send_msg");
    assert_eq!(sent[0]["params"]["openid"], "member-openid");
    assert_eq!(
        sent[0]["params"]["message"],
        serde_json::json!([{"type": "text", "data": {"text": "hi"}}])
    );
}

#[tokio::test]
async fn send_routed_notify_does_not_wait_for_receipt() {
    use crate::api::routed::RuntimeMessageTarget;
    let route = crate::core::RuntimeBotRoute::new("qq_official", "instance-x", "app-id-x");
    let (bot, sent) = routed_bot(route.clone(), Value::Null);

    bot.send_routed_notify(&RuntimeMessageTarget::private(route, "member-openid"), "hi")
        .await
        .unwrap();

    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["action"], "send_msg");
    assert_eq!(sent[0]["params"]["openid"], "member-openid");
}

#[tokio::test]
async fn send_routed_returns_exact_string_ids_from_receipt() {
    use crate::api::routed::RuntimeMessageTarget;
    let route = crate::core::RuntimeBotRoute::new("discord", "instance-x", "app-id-x");
    let (bot, _sent) = routed_bot(
        route.clone(),
        serde_json::json!({"message_id": "18446744073709551615"}),
    );

    let receipt = bot
        .send_routed(
            &RuntimeMessageTarget::channel(route, "channel", Some("guild")),
            "hi",
        )
        .await
        .unwrap();
    assert_eq!(
        receipt.message_ids,
        vec!["18446744073709551615".to_string()]
    );
}

#[tokio::test]
async fn send_routed_offline_route_returns_clear_error() {
    use crate::api::routed::RuntimeMessageTarget;
    let route = crate::core::RuntimeBotRoute::new("telegram", "instance-x", "app-id-x");
    let (bot, _sent) = routed_bot(
        crate::core::RuntimeBotRoute::new("qq_official", "i", "b"),
        Value::Null,
    );

    let err = bot
        .send_routed(&RuntimeMessageTarget::private(route, "1"), "hi")
        .await
        .unwrap_err();
    assert!(matches!(err, crate::error::NuonoError::Connection(_)));
}

#[test]
fn native_sender_id_prefers_openid_then_reply_user_id_then_numeric_fallback() {
    let qq_ctx = MessageContext::from_onebot_json(&json!({
        "post_type": "message",
        "self_id": 100,
        "user_id": 999888,
        "openid": "789BBEAE7C5853743BEDC07EEFF3B37E",
        "message_type": "group",
        "raw_message": "问候"
    }))
    .expect("qq context");
    assert_eq!(
        qq_ctx.native_sender_id(),
        "789BBEAE7C5853743BEDC07EEFF3B37E"
    );

    let onebot_ctx = MessageContext::from_onebot_json(&json!({
        "post_type": "message",
        "self_id": 100,
        "user_id": 23456789,
        "message_type": "group",
        "raw_message": "问候"
    }))
    .expect("onebot context");
    assert_eq!(onebot_ctx.native_sender_id(), "23456789");

    let blank_openid_ctx = MessageContext::from_onebot_json(&json!({
        "post_type": "message",
        "self_id": 100,
        "user_id": 555,
        "openid": "  ",
        "reply_context": { "user_id": "0012345" },
        "message_type": "private",
        "raw_message": "hi"
    }))
    .expect("fallback context");
    assert_eq!(blank_openid_ctx.native_sender_id(), "0012345");
}

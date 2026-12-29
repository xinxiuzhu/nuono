use super::*;
use std::sync::Mutex;

#[derive(Default)]
struct Output {
    texts: Mutex<Vec<String>>,
    quotes: Mutex<Vec<bool>>,
    controls: Mutex<Vec<Value>>,
    reject_open: bool,
    fail_update: bool,
    slow_update: bool,
}
#[async_trait::async_trait]
impl ReplyOutput for Output {
    async fn text(&self, text: String, quote: bool) -> bool {
        self.texts.lock().unwrap().push(text);
        self.quotes.lock().unwrap().push(quote);
        true
    }
    fn native_request(&self) -> Option<Value> {
        Some(json!({"target":"synthetic"}))
    }
    async fn control(&self, params: Value) -> Result<Value> {
        self.controls.lock().unwrap().push(params.clone());
        if self.slow_update && params["operation"] == "update" {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        if (self.reject_open && params["operation"] == "open")
            || (self.fail_update && params["operation"] == "update")
        {
            return Err(NuonoError::MessageSend(
                "synthetic transport failure".into(),
            ));
        }
        Ok(json!({"protocol":1,"stream_id":params["stream_id"]}))
    }
}
fn task(
    tx: watch::Sender<OutputProgress>,
    text: &str,
    delay: Duration,
    complete: bool,
) -> AgentRunTask {
    let text = text.to_owned();
    Box::pin(async move {
        tx.send_replace(OutputProgress {
            content: text.clone(),
            active_tools: Vec::new(),
            complete,
        });
        tokio::time::sleep(delay).await;
        Ok(nuono_agent::run::AgentRunReply {
            run_id: "run".into(),
            context: nuono_app::agent::AgentContext::from_runtime_event(
                1,
                &json!({"post_type":"message","user_id":2,"message":"hi"}),
            )
            .unwrap(),
            content: if complete {
                text
            } else {
                "模型调用中断".into()
            },
            sticker: None,
            generated_images: Vec::new(),
            generated_audio: Vec::new(),
            error: (!complete).then(|| AgentRunErrorInfo {
                status: "failed".into(),
                model: Some("fixture-model".into()),
                detail: "模型调用中断".into(),
            }),
        })
    })
}
fn policy(mode: OutputMode) -> OutputPolicy {
    OutputPolicy {
        mode,
        interval_ms: 300,
        segment_chars: 80,
        debounce_ms: 0,
    }
}

fn quote_plan(mode: QuoteReplyMode) -> QuoteDeliveryPlan {
    QuoteDeliveryPlan {
        mode,
        session_id: "test-session".into(),
        trigger_seq: 0,
        triggered_at: Instant::now(),
        is_group: true,
        user_replied_to_history: false,
        activity: std::sync::Arc::new(SessionActivityTracker::new()),
    }
}

#[tokio::test]
async fn whitespace_only_prefix_waits_for_visible_text_before_opening_a_native_stream() {
    let output = Output::default();
    let mut delivery = Delivery::new(
        &output,
        policy(OutputMode::Native),
        quote_plan(QuoteReplyMode::Always),
    );
    delivery.flush(" \n", false).await.unwrap();
    assert!(output.controls.lock().unwrap().is_empty());
    delivery.flush(" \n答案", false).await.unwrap();
    assert_eq!(
        output.controls.lock().unwrap().last().unwrap()["content"],
        " \n答案"
    );
}

#[tokio::test(start_paused = true)]
async fn segmented_output_does_not_send_blank_prefix_or_trailing_whitespace_messages() {
    let output = Output::default();
    let (tx, rx) = watch::channel(Default::default());
    let text = format!("{}{} \n", " ".repeat(80), "诺".repeat(80));
    deliver_to(
        &output,
        task(tx, &text, Duration::from_secs(1), true),
        rx,
        policy(OutputMode::Segmented),
        quote_plan(QuoteReplyMode::Always),
        None,
    )
    .await;
    assert_eq!(*output.texts.lock().unwrap(), ["诺".repeat(80)]);
}

#[tokio::test(start_paused = true)]
async fn unsupported_native_open_buffers_once_and_never_sends_updates() {
    let output = Output {
        reject_open: true,
        ..Default::default()
    };
    let (tx, rx) = watch::channel(Default::default());
    deliver_to(
        &output,
        task(tx, "最终答案", Duration::from_secs(1), true),
        rx,
        policy(OutputMode::Native),
        quote_plan(QuoteReplyMode::Always),
        None,
    )
    .await;
    assert_eq!(*output.texts.lock().unwrap(), ["最终答案"]);
    assert!(
        output
            .controls
            .lock()
            .unwrap()
            .iter()
            .all(|value| value["operation"] != "update")
    );
}

#[tokio::test(start_paused = true)]
async fn native_completion_uses_one_handle_and_does_not_repeat_the_body_as_text() {
    let output = Output::default();
    let (tx, rx) = watch::channel(Default::default());
    deliver_to(
        &output,
        task(tx, "最终答案", Duration::from_secs(1), true),
        rx,
        policy(OutputMode::Native),
        quote_plan(QuoteReplyMode::Always),
        None,
    )
    .await;
    assert!(output.texts.lock().unwrap().is_empty());
    let calls = output.controls.lock().unwrap();
    assert_eq!(calls.iter().filter(|v| v["operation"] == "open").count(), 1);
    assert_eq!(calls.last().unwrap()["operation"], "complete");
    assert!(
        calls
            .iter()
            .all(|v| v["stream_id"] == calls[0]["stream_id"])
    );
}

#[tokio::test(start_paused = true)]
async fn uncertain_stream_send_does_not_fall_back_to_replaying_the_answer() {
    let output = Output {
        fail_update: true,
        ..Default::default()
    };
    let (tx, rx) = watch::channel(Default::default());
    let err = deliver_to(
        &output,
        task(tx, "不能重复的答案", Duration::from_secs(1), true),
        rx,
        policy(OutputMode::Native),
        quote_plan(QuoteReplyMode::Always),
        None,
    )
    .await;
    assert!(
        output.texts.lock().unwrap().is_empty(),
        "未配置异常回复时投递中断不得向群聊发送技术报错或重放正文"
    );
    assert!(
        err.is_some_and(|e| e.status == "delivery_failed"),
        "投递中断应返回站长告警错误信息"
    );
    assert!(
        output
            .controls
            .lock()
            .unwrap()
            .iter()
            .all(|v| v["operation"] != "complete")
    );
}

#[tokio::test(start_paused = true)]
async fn segmented_delivery_preserves_unicode_without_replaying_prefixes() {
    let output = Output::default();
    let (tx, rx) = watch::channel(Default::default());
    let text = "诺🙂".repeat(90);
    deliver_to(
        &output,
        task(tx, &text, Duration::from_secs(1), true),
        rx,
        policy(OutputMode::Segmented),
        quote_plan(QuoteReplyMode::Always),
        None,
    )
    .await;
    let texts = output.texts.lock().unwrap();
    assert_eq!(texts.concat(), text);
    assert_eq!(texts.len(), 3);
    assert!(texts.iter().all(|text| text.chars().count() <= 80));
    // 分段连发时仅首段附带引用，后续段落不再重复引用。
    assert_eq!(*output.quotes.lock().unwrap(), [true, false, false]);
    assert!(output.controls.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn truncated_model_output_has_no_successful_done_frame() {
    let output = Output::default();
    let (tx, rx) = watch::channel(Default::default());
    deliver_to(
        &output,
        task(tx, "部分内容", Duration::from_secs(1), false),
        rx,
        policy(OutputMode::Native),
        quote_plan(QuoteReplyMode::Always),
        None,
    )
    .await;
    assert_eq!(*output.texts.lock().unwrap(), ["模型调用中断"]);
    assert!(
        output
            .controls
            .lock()
            .unwrap()
            .iter()
            .all(|v| v["operation"] != "complete")
    );
}

#[tokio::test(start_paused = true)]
async fn failed_run_interrupts_a_slow_platform_wait_without_completing_its_partial_text() {
    let output = Output {
        slow_update: true,
        ..Default::default()
    };
    let (tx, rx) = watch::channel(Default::default());
    let started = Instant::now();
    deliver_to(
        &output,
        task(tx, "部分内容", Duration::from_secs(1), false),
        rx,
        policy(OutputMode::Native),
        quote_plan(QuoteReplyMode::Always),
        None,
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(*output.texts.lock().unwrap(), ["模型调用中断"]);
    assert!(
        output
            .controls
            .lock()
            .unwrap()
            .iter()
            .all(|value| value["operation"] != "complete")
    );
}

#[test]
fn auto_quote_adapts_to_group_interruption_slow_reply_and_private_chat() {
    let now = Instant::now();
    let group_quiet = QuoteDeliveryPlan {
        mode: QuoteReplyMode::Auto,
        session_id: "g1".into(),
        trigger_seq: 10,
        triggered_at: now,
        is_group: true,
        user_replied_to_history: false,
        activity: std::sync::Arc::new(SessionActivityTracker::new()),
    };
    // 群聊安静且无人插话时，正常模型推理耗时（如 30 秒）直接接话，不机械引用。
    assert!(!group_quiet.should_quote_at(10, now + Duration::from_secs(2)));
    assert!(!group_quiet.should_quote_at(10, now + Duration::from_secs(30)));
    // 思考期间群里有人插话：立即自动引用。
    assert!(group_quiet.should_quote_at(11, now + Duration::from_secs(2)));
    // 群聊回复耗时超过 2 分钟兜底阈值：自动引用避免脱节。
    assert!(group_quiet.should_quote_at(10, now + Duration::from_secs(121)));

    let private_dm = QuoteDeliveryPlan {
        is_group: false,
        ..group_quiet
    };
    // 私聊即使耗时较久且无人插话也不机械引用。
    assert!(!private_dm.should_quote_at(10, now + Duration::from_secs(15)));
    // 私聊期间对方又发了新消息：自动引用。
    assert!(private_dm.should_quote_at(11, now + Duration::from_secs(2)));

    let replied_history = QuoteDeliveryPlan {
        user_replied_to_history: true,
        ..private_dm
    };
    assert!(replied_history.should_quote_at(10, now + Duration::from_secs(1)));
}

#[test]
fn split_chat_bubbles_respects_sentences_code_blocks_urls_and_bubble_cap() {
    // 1. 口语短句按自然标点拆成多条气泡，连续标点与引号不切碎。
    let rp = "才不要呢，猕猴桃自己去戳！休想借我的手去捣乱。不过看在你这么诚恳的份上……还是不行！";
    assert_eq!(
        split_chat_bubbles(rp, 400),
        vec![
            "才不要呢，猕猴桃自己去戳！",
            "休想借我的手去捣乱。",
            "不过看在你这么诚恳的份上……",
            "还是不行！",
        ]
    );

    // 2. 保护 URL 查询符不被 `?` 切开。
    let url = "你可以看这个页面 https://example.com/search?q=nuono&tab=1 里面有详细说明！";
    assert_eq!(split_chat_bubbles(url, 400), vec![url]);

    // 3. 代码块完整保留，不被内部换行或标点拆散。
    let code = "先执行这个命令：\n```sh\necho \"hi!\"\necho \"ok?\"\n```\n完事了直接刷新。";
    assert_eq!(
        split_chat_bubbles(code, 400),
        vec![
            "先执行这个命令：",
            "```sh\necho \"hi!\"\necho \"ok?\"\n```",
            "完事了直接刷新。",
        ]
    );

    // 4. 超过 4 句的长回复自动归并，避免群聊刷屏。
    let long = "第一句先说重点。第二句补充背景。第三句举个例子。第四句说明限制。第五句给出建议。第六句总结收尾。";
    let bubbles = split_chat_bubbles(long, 400);
    assert!(bubbles.len() <= MAX_NATURAL_CHAT_BUBBLES);
    assert_eq!(bubbles.concat(), long);
}

#[tokio::test(start_paused = true)]
async fn segmented_delivery_works_for_non_streaming_tool_runs_with_typing_delays() {
    let output = Output::default();
    let (_tx, rx) = watch::channel(OutputProgress::default());
    // 模拟启用工具的多轮任务：progress 从未收到流式更新，但最终回复仍应按自然气泡逐条发送。
    let tool_run: AgentRunTask = Box::pin(async {
        Ok(nuono_agent::run::AgentRunReply {
            run_id: "tool-run".into(),
            context: nuono_app::agent::AgentContext::from_runtime_event(
                1,
                &json!({"post_type":"message","user_id":2,"message":"hi"}),
            )
            .unwrap(),
            content: "哼，刚刚已经帮你们看过了！今天天气不错，出去走走吧。".into(),
            sticker: None,
            generated_images: Vec::new(),
            generated_audio: Vec::new(),
            error: None,
        })
    });
    let started = Instant::now();
    deliver_to(
        &output,
        tool_run,
        rx,
        OutputPolicy {
            mode: OutputMode::Segmented,
            interval_ms: 800,
            segment_chars: 400,
            debounce_ms: 0,
        },
        quote_plan(QuoteReplyMode::Always),
        None,
    )
    .await;
    assert_eq!(
        *output.texts.lock().unwrap(),
        vec!["哼，刚刚已经帮你们看过了！", "今天天气不错，出去走走吧。",]
    );
    assert_eq!(*output.quotes.lock().unwrap(), [true, false]);
    // 第二条气泡前应有拟人打字停顿。
    assert!(started.elapsed() >= Duration::from_millis(400));
}

#[test]
fn session_activity_eviction_keeps_map_bounded() {
    let map = DashMap::new();
    let now = Instant::now();
    for idx in 0..(MAX_SESSION_ACTIVITY_ENTRIES + 64) {
        map.insert(
            format!("session-{idx}"),
            SessionActivityEntry {
                seq: idx as u64,
                last_seen: now,
            },
        );
    }
    evict_stale_session_activities(&map, now);
    assert_eq!(map.len(), MAX_SESSION_ACTIVITY_ENTRIES / 2);
}

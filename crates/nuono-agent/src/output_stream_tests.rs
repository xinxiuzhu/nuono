use super::*;
use crate::output::OutputProgress;
use crate::runtime::ProviderRouteScenario;
use std::collections::VecDeque;

struct StreamProvider {
    plans: Mutex<VecDeque<Vec<std::result::Result<ChatStreamChunk, AiError>>>>,
    streams: AtomicUsize,
    buffered: AtomicUsize,
    hold: AtomicBool,
    held_sender:
        Mutex<Option<tokio::sync::mpsc::Sender<std::result::Result<ChatStreamChunk, AiError>>>>,
}
#[async_trait::async_trait]
impl AiService for StreamProvider {
    async fn chat(&self, _: ChatRequest) -> std::result::Result<ChatResponse, AiError> {
        self.buffered.fetch_add(1, Ordering::SeqCst);
        Ok(ChatResponse {
            id: "buffered".into(),
            model: "test".into(),
            content: "buffered".into(),
            reasoning: None,
            usage: UsageInfo {
                prompt_tokens: 1,
                completion_tokens: 1,
                total_tokens: 2,
                cached_input_tokens: None,
            },
            finish_reason: Some("stop".into()),
            tool_calls: vec![],
            continuation: vec![],
        })
    }
    async fn chat_stream(
        &self,
        request: ChatRequest,
    ) -> std::result::Result<
        tokio::sync::mpsc::Receiver<std::result::Result<ChatStreamChunk, AiError>>,
        AiError,
    > {
        assert!(request.tools.is_empty());
        self.streams.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        if self.hold.load(Ordering::SeqCst) {
            *self.held_sender.lock().unwrap() = Some(tx);
            return Ok(rx);
        }
        for item in self.plans.lock().unwrap().pop_front().expect("stream plan") {
            tx.try_send(item).unwrap();
        }
        Ok(rx)
    }
    fn service_name(&self) -> &str {
        "stream-fixture"
    }
}
struct StreamFactory(Arc<StreamProvider>);
impl ModelProviderFactory for StreamFactory {
    fn create(&self, _: &AiConfig) -> std::result::Result<Arc<dyn AiService>, AiError> {
        Ok(self.0.clone())
    }
}
fn chunk(text: &str, finished: bool) -> std::result::Result<ChatStreamChunk, AiError> {
    Ok(ChatStreamChunk {
        id: "stream".into(),
        model: "test".into(),
        delta_content: text.into(),
        delta_reasoning: String::new(),
        finish_reason: finished.then(|| "stop".into()),
        tool_call_deltas: Vec::new(),
        usage: None,
    })
}
fn fixture(
    plans: Vec<Vec<std::result::Result<ChatStreamChunk, AiError>>>,
) -> (AgentRuntime, Arc<StreamProvider>) {
    let provider = Arc::new(StreamProvider {
        plans: Mutex::new(plans.into()),
        streams: AtomicUsize::new(0),
        buffered: AtomicUsize::new(0),
        hold: AtomicBool::new(false),
        held_sender: Mutex::new(None),
    });
    let mut cfg = Config::default();
    cfg.0.get_mut().unwrap().agent_autonomy = "reply_only".into();
    let runtime = AgentRuntime::with_ports(
        Arc::new(Store::default()),
        Arc::new(cfg),
        Arc::new(StreamFactory(provider.clone())),
        Arc::new(ToolRegistry::new()),
    );
    (runtime, provider)
}
#[tokio::test]
async fn reply_only_run_publishes_a_completed_prefix_and_keeps_run_ownership() {
    let (runtime, provider) = fixture(vec![vec![chunk("诺", false), chunk("诺🙂", true)]]);
    let (tx, rx) = tokio::sync::watch::channel(OutputProgress::default());
    let task = runtime
        .submit_text_with_output(context(2, "hi"), tx)
        .await
        .unwrap()
        .unwrap();
    let reply = task.await.unwrap();
    assert_eq!(reply.content, "诺诺🙂");
    assert!(rx.borrow().complete);
    assert_eq!(rx.borrow().content, reply.content);
    assert_eq!(provider.streams.load(Ordering::SeqCst), 1);
    assert_eq!(provider.buffered.load(Ordering::SeqCst), 0);
    runtime.wait_for_idle().await.unwrap();
}
#[tokio::test]
async fn tool_autonomy_keeps_the_existing_buffered_path_even_with_an_observer() {
    let (mut runtime, provider) = fixture(vec![]);
    runtime.config = Arc::new(Config::default());
    let (tx, rx) = tokio::sync::watch::channel(OutputProgress::default());
    let reply = runtime
        .submit_text_with_output(context(2, "hi"), tx)
        .await
        .unwrap()
        .unwrap()
        .await
        .unwrap();
    assert_eq!(reply.content, "buffered");
    assert_eq!(provider.streams.load(Ordering::SeqCst), 0);
    assert!(!rx.borrow().complete);
}
#[tokio::test]
async fn provider_fallback_is_allowed_only_before_a_prefix_is_published() {
    for published in [false, true] {
        let mut first = vec![];
        if published {
            first.push(chunk("旧开头", false));
        }
        first.push(Err(AiError::RequestFailed("interrupted".into())));
        let (runtime, provider) = fixture(vec![first, vec![chunk("新模型答案", true)]]);
        let cfg = runtime.config.ai_settings().await;
        let ai_cfg = cfg.to_ai_config().unwrap();
        let mut candidates = runtime
            .build_provider_candidates(&cfg, &ai_cfg, ProviderRouteScenario::Chat)
            .await;
        candidates.extend(
            runtime
                .build_provider_candidates(
                    &cfg,
                    &AiConfig {
                        model: "fallback".into(),
                        ..ai_cfg
                    },
                    ProviderRouteScenario::Chat,
                )
                .await,
        );
        let (tx, rx) = tokio::sync::watch::channel(OutputProgress::default());
        let result = runtime
            .chat_with_fallback_output(
                &context(2, "hi"),
                "session",
                candidates,
                ChatRequest::new(vec![ChatMessage::user("hi")]),
                1,
                false,
                false,
                Some(&tx),
            )
            .await;
        assert_eq!(
            provider.streams.load(Ordering::SeqCst),
            if published { 1 } else { 2 }
        );
        assert_eq!(result.is_err(), published);
        assert_eq!(
            rx.borrow().content,
            if published {
                "旧开头"
            } else {
                "新模型答案"
            }
        );
        assert_eq!(rx.borrow().complete, !published);
    }
}
#[tokio::test]
async fn truncated_and_oversized_model_streams_never_claim_completion() {
    for plan in [
        vec![chunk("partial", false)],
        vec![chunk(
            &"x".repeat(crate::output::MAX_OUTPUT_BYTES + 1),
            true,
        )],
    ] {
        let (runtime, _) = fixture(vec![plan]);
        let (tx, rx) = tokio::sync::watch::channel(OutputProgress::default());
        let reply = runtime
            .submit_text_with_output(context(2, "hi"), tx)
            .await
            .unwrap()
            .unwrap()
            .await
            .unwrap();
        assert!(
            reply.content.is_empty(),
            "未配置角色异常回复时应对聊天用户静默，避免泄露技术报错"
        );
        assert!(
            reply
                .error
                .as_ref()
                .is_some_and(|err| err.detail.contains("模型调用失败"))
        );
        assert!(!rx.borrow().complete);
        assert!(rx.borrow().content.len() <= crate::output::MAX_OUTPUT_BYTES);
    }
}

#[tokio::test]
async fn cancellation_closes_the_provider_receiver_and_releases_its_model_permit() {
    let (runtime, provider) = fixture(vec![]);
    provider.hold.store(true, Ordering::SeqCst);
    let baseline = runtime.resources.models.available_permits();
    let (tx, rx) = tokio::sync::watch::channel(OutputProgress::default());
    let task = runtime
        .submit_text_with_output(context(2, "hi"), tx)
        .await
        .unwrap()
        .unwrap();
    let worker = tokio::spawn(task);
    until(|| {
        provider.streams.load(Ordering::SeqCst) == 1
            && provider.held_sender.lock().unwrap().is_some()
    })
    .await;
    assert_eq!(runtime.resources.models.available_permits(), baseline - 1);
    let session = runtime.runs.iter().next().unwrap().key().clone();
    let run = runtime
        .db
        .active_agent_run(&session)
        .await
        .unwrap()
        .unwrap();
    runtime.cancel_run(&run.id).await.unwrap();
    assert_eq!(worker.await.unwrap().unwrap().content, "任务已取消");
    assert!(
        provider
            .held_sender
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .is_closed()
    );
    assert_eq!(runtime.resources.models.available_permits(), baseline);
    assert!(!rx.borrow().complete);
}

#[tokio::test]
async fn web_assistant_streams_with_web_search_tool_and_reports_active_tools() {
    struct MockWebSearch;
    #[async_trait::async_trait]
    impl AgentTool for MockWebSearch {
        fn name(&self) -> &str {
            "web.search"
        }
        fn description(&self) -> &str {
            "mock web search"
        }
        async fn call(&self, _: AgentToolContext, input: Value) -> Result<Value> {
            Ok(json!({ "query": input["query"], "results": ["Nuono 实时新闻"] }))
        }
    }

    struct ToolStreamProvider {
        round: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl AiService for ToolStreamProvider {
        async fn chat(&self, _: ChatRequest) -> std::result::Result<ChatResponse, AiError> {
            Err(AiError::Other("web assistant should stream".into()))
        }
        async fn chat_stream(
            &self,
            request: ChatRequest,
        ) -> std::result::Result<
            tokio::sync::mpsc::Receiver<std::result::Result<ChatStreamChunk, AiError>>,
            AiError,
        > {
            let round = self.round.fetch_add(1, Ordering::SeqCst);
            assert!(
                request.tools.iter().any(|tool| tool.name == "web.search"),
                "web.search must be exposed to web assistant when web search is enabled"
            );
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            if round == 0 {
                tx.try_send(Ok(ChatStreamChunk {
                    id: "r0".into(),
                    model: "test".into(),
                    delta_content: String::new(),
                    delta_reasoning: String::new(),
                    finish_reason: Some("tool_calls".into()),
                    tool_call_deltas: vec![nuono_app::ai::ChatStreamToolCallDelta {
                        index: 0,
                        id: Some("call_web_1".into()),
                        name: Some("web.search".into()),
                        arguments_delta: r#"{"query":"今日新闻"}"#.into(),
                    }],
                    usage: None,
                }))
                .unwrap();
            } else {
                tx.try_send(Ok(ChatStreamChunk {
                    id: "r1".into(),
                    model: "test".into(),
                    delta_content: "已检索到".into(),
                    delta_reasoning: String::new(),
                    finish_reason: None,
                    tool_call_deltas: Vec::new(),
                    usage: None,
                }))
                .unwrap();
                tx.try_send(Ok(ChatStreamChunk {
                    id: "r1".into(),
                    model: "test".into(),
                    delta_content: " Nuono 实时新闻".into(),
                    delta_reasoning: String::new(),
                    finish_reason: Some("stop".into()),
                    tool_call_deltas: Vec::new(),
                    usage: None,
                }))
                .unwrap();
            }
            Ok(rx)
        }
        fn service_name(&self) -> &str {
            "tool-stream-fixture"
        }
    }
    struct ToolStreamFactory(Arc<ToolStreamProvider>);
    impl ModelProviderFactory for ToolStreamFactory {
        fn create(&self, _: &AiConfig) -> std::result::Result<Arc<dyn AiService>, AiError> {
            Ok(self.0.clone())
        }
    }

    let mut cfg = Config::default();
    {
        let ai = cfg.0.get_mut().unwrap();
        ai.assistant.enabled = true;
        ai.agent_autonomy = "low_risk_tools".into();
        ai.web.search.enabled = true;
    }
    let tools = ToolRegistry::new();
    tools.register(MockWebSearch).unwrap();
    let provider = Arc::new(ToolStreamProvider {
        round: AtomicUsize::new(0),
    });
    let runtime = AgentRuntime::with_ports(
        Arc::new(Store::default()),
        Arc::new(cfg),
        Arc::new(ToolStreamFactory(provider.clone())),
        Arc::new(tools),
    );
    let mut ctx = AgentContext::for_account_chat(
        "assistant",
        7,
        "帮我查查今日新闻".into(),
        "你是个人助手".into(),
    );
    ctx.account_chat.as_mut().unwrap().assistant = true;

    let (tx, rx) = tokio::sync::watch::channel(OutputProgress::default());
    let task = runtime
        .submit_text_with_output(ctx, tx)
        .await
        .unwrap()
        .unwrap();
    let reply = task.await.unwrap();
    assert_eq!(reply.content, "已检索到 Nuono 实时新闻");
    assert_eq!(provider.round.load(Ordering::SeqCst), 2);
    assert!(rx.borrow().complete);
    assert_eq!(rx.borrow().content, "已检索到 Nuono 实时新闻");
    assert!(rx.borrow().active_tools.is_empty());
    runtime.wait_for_idle().await.unwrap();
}

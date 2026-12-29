use super::*;

struct AvatarResolver {
    calls: std::sync::Mutex<Vec<(String, usize)>>,
    bytes: Vec<u8>,
}
#[async_trait::async_trait]
impl nuono_app::media::ImageResolver for AvatarResolver {
    async fn resolve_image(
        &self,
        source: &str,
        limit: usize,
    ) -> Result<nuono_app::media::ImageUpload> {
        self.calls.lock().unwrap().push((source.into(), limit));
        Ok(nuono_app::media::ImageUpload {
            bytes: self.bytes.clone(),
            file_name: "avatar.png".into(),
            content_type: "image/png",
        })
    }
}
fn avatar_params() -> serde_json::Value {
    serde_json::json!({"identity":{"platform":"one_bot","kind":"user","scheme":"numeric","value":"123456789"},"size":256,"max_bytes":1024})
}
#[tokio::test]
async fn onebot_file_read_is_explicitly_unsupported_without_forwarding_unknown_api() {
    let resolver = Arc::new(AvatarResolver {
        calls: Default::default(),
        bytes: vec![],
    });
    let (sender, mut receiver) = mpsc::channel(1);
    let sink = OneBotRuntimeActionSink {
        api_client: Arc::new(ApiClient::new()),
        sender,
        avatar_resolver: resolver.clone(),
        avatar_source: Arc::new(|_| Ok(Some("fixture:avatar".into()))),
    };
    let action = serde_json::json!({"action":"read_inbound_file","params":{
        "source":"opaque-native-file", "message_id":"001", "max_bytes":1024
    }});
    assert_eq!(
        sink.call_action(action.clone()).await.unwrap(),
        serde_json::json!({"status":"unsupported"})
    );
    assert!(sink.send_action(action).await.is_err());
    assert!(resolver.calls.lock().unwrap().is_empty());
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}
#[tokio::test]
async fn onebot_file_send_does_not_forward_private_upload_protocols() {
    let resolver = Arc::new(AvatarResolver {
        calls: Default::default(),
        bytes: vec![],
    });
    let (sender, mut receiver) = mpsc::channel(1);
    let sink = OneBotRuntimeActionSink {
        api_client: Arc::new(ApiClient::new()),
        sender,
        avatar_resolver: resolver.clone(),
        avatar_source: Arc::new(|_| Ok(Some("fixture:avatar".into()))),
    };
    let action = serde_json::json!({"action":"send_file","params":{
        "target":{"type":"group","group_id":"001"},"base64":"e30=","file_name":"export.json","content_type":"application/json"
    }});
    assert_eq!(
        sink.call_action(action.clone()).await.unwrap(),
        serde_json::json!({"status":"unsupported"})
    );
    assert!(sink.send_action(action).await.is_err());
    assert!(resolver.calls.lock().unwrap().is_empty());
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}
#[tokio::test]
async fn onebot_avatar_calls_the_host_reader_without_sending_a_protocol_action() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let png = b"\x89PNG\r\n\x1a\nfixture";
    let resolver = Arc::new(AvatarResolver {
        calls: Default::default(),
        bytes: png.to_vec(),
    });
    let (sender, mut receiver) = mpsc::channel(1);
    let sink = OneBotRuntimeActionSink {
        api_client: Arc::new(ApiClient::new()),
        sender,
        avatar_resolver: resolver.clone(),
        avatar_source: Arc::new(|_| Ok(Some("fixture:avatar".into()))),
    };
    let response = sink
        .call_action(serde_json::json!({"action":"read_user_avatar","params":avatar_params()}))
        .await
        .unwrap();
    assert!(
        sink.send_action(serde_json::json!({"action":"read_user_avatar","params":avatar_params()}))
            .await
            .is_err()
    );
    assert_eq!(
        response,
        serde_json::json!({"status":"available","base64":STANDARD.encode(png),"version":null})
    );
    assert_eq!(
        resolver.calls.lock().unwrap().as_slice(),
        &[("fixture:avatar".into(), 1024)]
    );
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}
#[tokio::test]
async fn onebot_avatar_rejects_invalid_requests_and_oversize_reader_results() {
    let resolver = AvatarResolver {
        calls: Default::default(),
        bytes: vec![0; 1025],
    };
    assert!(
        resolve_onebot_avatar(&avatar_params(), &resolver, &|_| Ok(Some(
            "fixture:avatar".into()
        )))
        .await
        .is_err()
    );
    let mut params = avatar_params();
    params["identity"]["kind"] = serde_json::json!("group");
    assert!(
        resolve_onebot_avatar(&params, &resolver, &|_| Ok(Some("fixture:avatar".into())))
            .await
            .is_err()
    );
    assert_eq!(resolver.calls.lock().unwrap().len(), 1);
}

#[test]
fn stale_connection_cannot_remove_reconnected_bot_sender() {
    let bot_txs = DashMap::new();
    let (old_tx, _old_rx) = mpsc::channel(1);
    let (new_tx, _new_rx) = mpsc::channel(1);
    bot_txs.insert(42, old_tx.clone());
    bot_txs.insert(42, new_tx.clone());

    assert!(!remove_bot_sender_if_current(&bot_txs, 42, &old_tx));
    assert!(
        bot_txs
            .get(&42)
            .is_some_and(|current| current.same_channel(&new_tx))
    );
    assert!(remove_bot_sender_if_current(&bot_txs, 42, &new_tx));
    assert!(!bot_txs.contains_key(&42));
}

#[tokio::test]
async fn full_outbound_queue_does_not_hold_registry_shard_during_send() {
    let bot_txs = DashMap::new();
    let (old_tx, mut old_rx) = mpsc::channel(1);
    old_tx
        .send(TransportFrame::Text("occupied".into()))
        .await
        .unwrap();
    bot_txs.insert(42, old_tx.clone());

    let pending = send_to_registered_bot(&bot_txs, 42, "pending".into());
    tokio::pin!(pending);
    assert!(futures::poll!(pending.as_mut()).is_pending());
    assert!(
        !bot_txs.try_get_mut(&42).is_locked(),
        "a capacity waiter must not retain a DashMap shard guard"
    );

    assert!(remove_bot_sender_if_current(&bot_txs, 42, &old_tx));
    let (new_tx, mut new_rx) = mpsc::channel(1);
    bot_txs.insert(42, new_tx.clone());
    old_rx.recv().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(1), pending)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(old_rx.recv().await, Some(TransportFrame::Text(text)) if text == "pending"));
    assert!(matches!(
        new_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(!remove_bot_sender_if_current(&bot_txs, 42, &old_tx));
    assert!(remove_bot_sender_if_current(&bot_txs, 42, &new_tx));
}

mod scheduler_loop_tests {
    use super::*;
    use sea_orm::{ConnectionTrait, TransactionTrait};

    #[tokio::test]
    async fn database_blocked_start_releases_scheduler_when_connection_manager_is_gone() {
        let db = crate::test_support::test_db(1).await;
        let transaction = db.orm().begin().await.unwrap();
        let (scheduler, events) = Scheduler::new(db.clone());
        let scheduler = Arc::new(scheduler);
        let worker = tokio::spawn(ConnectionManager::scheduler_event_loop(
            scheduler.clone(),
            events,
            std::sync::Weak::new(),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(
            !worker.is_finished(),
            "startup must wait for the occupied pool"
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), worker)
            .await
            .expect("lost ownership must cancel startup without waiting for a connection")
            .unwrap();
        assert!(*scheduler.shutdown_receiver().borrow());
        assert_eq!(scheduler.job_count(), 0);
        // 启动流程被中途取消时也必须正确释放生命周期锁；
        // 由于此时数据库连接池仍被占满，这里通过非阻塞的状态检查来验证锁已释放。
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_millis(200), scheduler.reload())
                .await
                .unwrap(),
            Err(crate::error::NuonoError::Conflict(_))
        ));
        transaction.rollback().await.unwrap();
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn failed_start_keeps_the_receiver_alive_for_reload_and_shutdown_wakes_it() {
        let db = crate::test_support::test_db(1).await;
        db.orm()
            .execute_unprepared("ALTER TABLE nuono_scheduled_tasks RENAME TO unavailable_tasks")
            .await
            .unwrap();
        let (scheduler, events) = Scheduler::new(db.clone());
        let scheduler = Arc::new(scheduler);
        let owner = scheduler.clone();
        let worker = tokio::spawn(ConnectionManager::scheduler_event_loop(
            owner,
            events,
            std::sync::Weak::new(),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!worker.is_finished());
        db.orm()
            .execute_unprepared("ALTER TABLE unavailable_tasks RENAME TO nuono_scheduled_tasks")
            .await
            .unwrap();
        scheduler.reload().await.unwrap();
        scheduler.shutdown().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), worker)
            .await
            .unwrap()
            .unwrap();
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn idle_scheduler_worker_exits_when_its_connection_manager_is_gone() {
        let db = crate::test_support::test_db(1).await;
        let (scheduler, events) = Scheduler::new(db.clone());
        let scheduler = Arc::new(scheduler);
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            ConnectionManager::scheduler_event_loop(
                scheduler.clone(),
                events,
                std::sync::Weak::new(),
            ),
        )
        .await
        .unwrap();
        assert!(*scheduler.shutdown_receiver().borrow());
        assert_eq!(scheduler.job_count(), 0);
        db.shutdown().await.unwrap();
    }
}

fn inbound_post(event: serde_json::Value) -> InboundPostEvent {
    InboundPostEvent {
        received_at: std::time::Instant::now(),
        receipt: None,
        bot_id: 42,
        text: event.to_string(),
        event,
        route: None,
    }
}

#[test]
fn onebot_pending_backlog_sheds_low_priority_and_evicts_before_overload() {
    let mut pending = std::collections::VecDeque::new();
    let meta = || serde_json::json!({"post_type": "meta_event", "meta_event_type": "heartbeat"});
    let notice = || serde_json::json!({"post_type": "notice", "notice_type": "group_increase"});
    let interaction = || serde_json::json!({"post_type": "notice", "notice_type": "interaction"});
    let message = |id: usize| serde_json::json!({"post_type": "message", "message_type": "group", "message_id": id});

    // 健康水位以下全量接纳，保留心跳与普通通知。
    assert_eq!(
        admit_pending_event(&mut pending, inbound_post(meta())),
        PendingAdmission::Queued
    );
    assert_eq!(
        admit_pending_event(&mut pending, inbound_post(notice())),
        PendingAdmission::Queued
    );
    for id in 0..(EVENT_SOFT_SHED_WATERMARK - 2) {
        assert_eq!(
            admit_pending_event(&mut pending, inbound_post(message(id))),
            PendingAdmission::Queued
        );
    }
    assert_eq!(pending.len(), EVENT_SOFT_SHED_WATERMARK);

    // 达到软水位后，新到的心跳与普通通知被主动丢弃，而消息与交互通知继续进入高水位空间。
    assert_eq!(
        admit_pending_event(&mut pending, inbound_post(meta())),
        PendingAdmission::ShedIncoming(OneBotEventPriority::Meta)
    );
    assert_eq!(
        admit_pending_event(&mut pending, inbound_post(notice())),
        PendingAdmission::ShedIncoming(OneBotEventPriority::Notice)
    );
    assert_eq!(
        admit_pending_event(&mut pending, inbound_post(interaction())),
        PendingAdmission::Queued
    );
    for id in 0..(EVENT_CHANNEL_SIZE - pending.len()) {
        assert_eq!(
            admit_pending_event(&mut pending, inbound_post(message(1000 + id))),
            PendingAdmission::Queued
        );
    }
    assert_eq!(pending.len(), EVENT_CHANNEL_SIZE);

    // 满载时收到高优消息，优先淘汰最早的心跳，其次淘汰最早的普通通知。
    assert_eq!(
        admit_pending_event(&mut pending, inbound_post(message(2001))),
        PendingAdmission::EvictedQueued(OneBotEventPriority::Meta)
    );
    assert_eq!(
        admit_pending_event(&mut pending, inbound_post(message(2002))),
        PendingAdmission::EvictedQueued(OneBotEventPriority::Notice)
    );
    // 队列中全部为高优事件后再次满载，才判定过载。
    assert_eq!(
        admit_pending_event(&mut pending, inbound_post(message(2003))),
        PendingAdmission::Overloaded
    );
    assert_eq!(pending.len(), EVENT_CHANNEL_SIZE);
}

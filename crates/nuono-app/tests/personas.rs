use nuono_app::persona::*;

#[test]
fn bindings_preserve_exact_identity_and_validate_scoped_platforms() {
    let key = PersonaBindingKey {
        platform: "onebot".into(),
        bot_id: "a:b".into(),
        group_id: "c".into(),
        namespace: None,
    };
    let other = PersonaBindingKey {
        bot_id: "a".into(),
        group_id: "b:c".into(),
        ..key.clone()
    };
    assert_ne!(key.canonical_key(), other.canonical_key());
    assert_ne!(
        key.canonical_key(),
        PersonaBindingKey {
            namespace: Some("app".into()),
            ..key.clone()
        }
        .canonical_key()
    );
    assert!(
        PersonaBindingKey {
            platform: "qq_official".into(),
            ..key.clone()
        }
        .validate()
        .is_err()
    );
    assert!(
        PersonaBindingKey {
            namespace: Some("".into()),
            ..key
        }
        .validate()
        .is_err()
    );
}

#[test]
fn character_and_asset_inputs_reject_overflow_and_arbitrary_paths() {
    let mut input = PersonaInput {
        name: "小菲比".into(),
        ..Default::default()
    };
    input.validate().unwrap();
    input.system_prompt = "x".repeat(65537);
    assert!(input.validate().is_err());
    let id = "11111111-1111-4111-8111-111111111111";
    validate_asset_filename(PersonaAssetKind::Avatar, &format!("{id}.png")).unwrap();
    validate_asset_filename(PersonaAssetKind::ReferenceAudio, &format!("{id}.wav")).unwrap();
    for invalid in [
        format!("../{id}.png"),
        format!("{id}.svg"),
        format!("{id}.PNG"),
        "file:///etc/passwd".into(),
    ] {
        assert!(validate_asset_filename(PersonaAssetKind::Avatar, &invalid).is_err());
    }
}

#[tokio::test]
async fn unconfigured_speech_provider_explicitly_reports_absence() {
    let result = UnconfiguredTtsProvider
        .synthesize(TtsRequest {
            text: "你好".into(),
            reference_audio: None,
            reference_text: String::new(),
            language: "zh".into(),
            voice_id: None,
        })
        .await;
    assert!(matches!(result, Err(TtsError::NotConfigured)));
}

#[test]
fn legacy_character_history_is_isolated_by_bot_and_channel() {
    let mut first = nuono_app::agent::AgentContext::from_runtime_event(
        1,
        &serde_json::json!({
            "post_type":"message", "user_id":2, "group_id":300,
            "message_type":"group", "raw_message":"/ai hello"
        }),
    )
    .unwrap();
    let base_session = first.base_session_id();
    assert_ne!(first.session_id(), base_session);
    assert!(first.session_id().starts_with("group:"));
    first.persona = Some(PersonaRecord {
        id: "11111111-1111-4111-8111-111111111111".into(),
        name: "小菲比".into(),
        description: String::new(),
        system_prompt: String::new(),
        enabled: true,
        avatar_filename: None,
        portrait_filename: None,
        reference_audio_filename: None,
        reference_text: String::new(),
        language: "zh".into(),
        tts_provider: None,
        voice_id: None,
        scope: nuono_app::persona::PersonaScope::AssignedGroups,
        trigger_keywords: Vec::new(),
        capability_tier: nuono_app::persona::PersonaCapabilityTier::FollowGlobal,
        output_mode: nuono_app::persona::PersonaOutputMode::FollowGlobal,
        quote_reply: nuono_app::persona::PersonaQuoteReply::FollowGlobal,
        expression_style: nuono_app::persona::PersonaExpressionStyle::FollowGlobal,
        max_output_tokens: None,
        run_max_tokens: None,
        quota_day_tokens: None,
        quota_month_tokens: None,
        quota_exceeded_reply: None,
        error_reply: None,
        stickers: Vec::new(),
        lorebook: Vec::new(),
        revision: 1,
        updated_at: String::new(),
    });
    let mut other_bot = first.clone();
    other_bot.bot_id = 2;
    let mut other_channel = first.clone();
    other_channel.channel_id = Some("channel-a".into());
    assert_ne!(first.session_id(), other_bot.session_id());
    assert_ne!(first.session_id(), other_channel.session_id());
    assert_eq!(first.base_session_id(), other_bot.base_session_id());
    assert_eq!(first.base_session_id(), other_channel.base_session_id());
    let mut edited = first.clone();
    edited.persona.as_mut().unwrap().revision = 2;
    assert_eq!(first.session_id(), edited.session_id());
    let restored: nuono_app::agent::AgentContext =
        serde_json::from_str(&serde_json::to_string(&first).unwrap()).unwrap();
    assert_eq!(first.session_id(), restored.session_id());
}

#[test]
fn persona_keywords_validation_matching_and_delivery_preferences() {
    use nuono_app::persona::{
        MAX_TRIGGER_KEYWORDS, PersonaCapabilityTier, PersonaExpressionStyle, PersonaOutputMode,
        PersonaQuoteReply, normalize_trigger_keywords,
    };

    let normalized = normalize_trigger_keywords(&[
        " 小菲比 ".into(),
        "".into(),
        "Phoebe".into(),
        "phoebe".into(),
        "菲比".into(),
    ])
    .unwrap();
    assert_eq!(normalized, vec!["小菲比", "Phoebe", "菲比"]);

    // 超过数量上限或包含空字符应拒绝。
    let too_many: Vec<String> = (0..=MAX_TRIGGER_KEYWORDS)
        .map(|i| format!("kw{i}"))
        .collect();
    assert!(normalize_trigger_keywords(&too_many).is_err());
    assert!(normalize_trigger_keywords(&["bad\0word".into()]).is_err());
    assert!(normalize_trigger_keywords(&["x".repeat(65)]).is_err());

    let record = PersonaRecord {
        id: "11111111-1111-4111-8111-111111111111".into(),
        name: "小菲比".into(),
        description: String::new(),
        system_prompt: String::new(),
        enabled: true,
        avatar_filename: None,
        portrait_filename: None,
        reference_audio_filename: None,
        reference_text: String::new(),
        language: "zh".into(),
        tts_provider: None,
        voice_id: None,
        scope: nuono_app::persona::PersonaScope::AssignedGroups,
        trigger_keywords: normalized,
        capability_tier: PersonaCapabilityTier::ChatOnly,
        output_mode: PersonaOutputMode::Segmented,
        quote_reply: PersonaQuoteReply::Never,
        expression_style: PersonaExpressionStyle::Lively,
        max_output_tokens: None,
        run_max_tokens: None,
        quota_day_tokens: None,
        quota_month_tokens: None,
        quota_exceeded_reply: None,
        error_reply: None,
        stickers: Vec::new(),
        lorebook: Vec::new(),
        revision: 1,
        updated_at: String::new(),
    };
    assert!(record.matches_trigger_keyword("小菲比 晚饭吃什么"));
    assert!(record.matches_trigger_keyword("hello PHOEBE!"));
    assert!(!record.matches_trigger_keyword("今天天气不错"));
    assert!(!record.matches_trigger_keyword("   "));

    assert_eq!(
        PersonaOutputMode::Segmented.resolve(nuono_app::agent::output::OutputMode::Complete),
        nuono_app::agent::output::OutputMode::Segmented
    );
    assert_eq!(
        PersonaOutputMode::FollowGlobal.resolve(nuono_app::agent::output::OutputMode::Native),
        nuono_app::agent::output::OutputMode::Native
    );
    use nuono_app::agent::output::QuoteReplyMode;
    assert_eq!(
        PersonaQuoteReply::Never.resolve(QuoteReplyMode::Always),
        QuoteReplyMode::Never
    );
    assert_eq!(
        PersonaQuoteReply::Always.resolve(QuoteReplyMode::Never),
        QuoteReplyMode::Always
    );
    assert_eq!(
        PersonaQuoteReply::Auto.resolve(QuoteReplyMode::Never),
        QuoteReplyMode::Auto
    );
    assert_eq!(
        PersonaQuoteReply::FollowGlobal.resolve(QuoteReplyMode::Auto),
        QuoteReplyMode::Auto
    );
    assert!((PersonaExpressionStyle::Precise.resolve_temperature(0.7) - 0.3).abs() < f32::EPSILON);
    assert!((PersonaExpressionStyle::Lively.resolve_temperature(0.7) - 1.0).abs() < f32::EPSILON);
    assert!(
        (PersonaExpressionStyle::FollowGlobal.resolve_temperature(0.55) - 0.55).abs()
            < f32::EPSILON
    );
}

#[test]
fn poke_event_only_targets_bot_and_ignores_self_or_others() {
    use nuono_app::agent::AgentContext;

    let group_poke = serde_json::json!({
        "post_type": "notice",
        "notice_type": "notify",
        "sub_type": "poke",
        "group_id": 300,
        "user_id": 20001,
        "target_id": 10000
    });
    let ctx = AgentContext::from_poke_event(10000, &group_poke, None).unwrap();
    assert_eq!(ctx.message_type, "group");
    assert_eq!(ctx.group_id, Some(300));
    assert_eq!(ctx.user_id, 20001);
    assert!(ctx.content.contains("戳了戳"));

    // 戳其他人时忽略。
    let other_poke = serde_json::json!({
        "post_type": "notice",
        "notice_type": "notify",
        "sub_type": "poke",
        "group_id": 300,
        "user_id": 20001,
        "target_id": 20002
    });
    assert!(AgentContext::from_poke_event(10000, &other_poke, None).is_none());

    // 机器人自戳时忽略，防止回环。
    let self_poke = serde_json::json!({
        "post_type": "notice",
        "notice_type": "notify",
        "sub_type": "poke",
        "group_id": 300,
        "user_id": 10000,
        "target_id": 10000
    });
    assert!(AgentContext::from_poke_event(10000, &self_poke, None).is_none());
}

#[test]
fn persona_sticker_label_validation_and_tag_extraction() {
    use nuono_app::persona::{
        PersonaSticker, extract_persona_sticker, strip_sticker_tags_for_stream,
        validate_optional_sticker_label, validate_sticker_description, validate_sticker_label,
    };

    assert_eq!(validate_sticker_label(" 开心 ").unwrap(), "开心");
    assert!(validate_sticker_label("   ").is_err());
    assert!(validate_sticker_label("坏[标签]").is_err());
    assert!(validate_sticker_label(&"乐".repeat(25)).is_err());
    assert_eq!(validate_optional_sticker_label("   ").unwrap(), "");
    assert_eq!(
        validate_sticker_description(" 捂脸不想上班 ").unwrap(),
        "捂脸不想上班"
    );
    assert!(validate_sticker_description("bad[desc]").is_err());

    let stickers = vec![
        PersonaSticker {
            id: "11111111-1111-4111-8111-111111111111".into(),
            label: "开心".into(),
            description: "竖大拇指点赞".into(),
            filename: "11111111-1111-4111-8111-111111111111.png".into(),
        },
        PersonaSticker {
            id: "22222222-2222-4222-8222-222222222222".into(),
            label: "委屈".into(),
            description: String::new(),
            filename: "22222222-2222-4222-8222-222222222222.gif".into(),
        },
        PersonaSticker {
            id: "33333333-3333-4333-8333-333333333333".into(),
            label: String::new(),
            description: String::new(),
            filename: "33333333-3333-4333-8333-333333333333.png".into(),
        },
    ];

    assert!(stickers[0].is_tagged());
    assert!(!stickers[2].is_tagged());

    let (clean, chosen) = extract_persona_sticker("太棒啦！[sticker:开心]", &stickers);
    assert_eq!(clean, "太棒啦！");
    assert_eq!(chosen.unwrap().label, "开心");

    // 兼容全角括号与全角冒号。
    let (clean2, chosen2) = extract_persona_sticker("好吧【sticker：委屈】", &stickers);
    assert_eq!(clean2, "好吧");
    assert_eq!(
        chosen2.unwrap().filename,
        "22222222-2222-4222-8222-222222222222.gif"
    );

    // 未知标签必须从回复正文中彻底清除，不泄漏原始标记，且不发送表情包。
    let (clean3, chosen3) =
        extract_persona_sticker("你好呀 [sticker:不存在] [普通括号保留]", &stickers);
    assert_eq!(clean3, "你好呀  [普通括号保留]");
    assert!(chosen3.is_none());

    // 流式输出暂缓尾部未闭合的 `[sticker:...` 前缀，同时不误伤普通方括号文本。
    assert_eq!(strip_sticker_tags_for_stream("太棒啦！ [sti"), "太棒啦！");
    assert_eq!(
        strip_sticker_tags_for_stream("太棒啦！[sticker:开心"),
        "太棒啦！"
    );
    assert_eq!(
        strip_sticker_tags_for_stream("太棒啦！ [sticker:开心]"),
        "太棒啦！"
    );
    assert_eq!(
        strip_sticker_tags_for_stream("普通 [方括号未闭合"),
        "普通 [方括号未闭合"
    );
}

#[test]
fn lorebook_normalizes_matches_by_keyword_rank_and_formats_tail_hint() {
    use nuono_app::persona::{PersonaLoreEntry, normalize_lorebook};

    let entries = normalize_lorebook(&[
        PersonaLoreEntry {
            title: " 隐海修会 ".into(),
            keywords: vec!["修会".into(), "拉古那".into(), "修会".into()],
            content: " 拉古那的教团组织，信奉岁主英白拉多。 ".into(),
            enabled: true,
        },
        PersonaLoreEntry {
            title: "".into(),
            keywords: vec!["菲比".into(), "启明之光".into()],
            content: "共鸣解放会召唤金色星辉法阵。".into(),
            enabled: true,
        },
        PersonaLoreEntry {
            title: "停用词条".into(),
            keywords: vec!["修会".into()],
            content: "停用词条不应被命中".into(),
            enabled: false,
        },
    ])
    .unwrap();
    assert_eq!(entries[0].title, "隐海修会");
    assert_eq!(entries[0].keywords, vec!["修会", "拉古那"]);
    assert_eq!(entries[1].title, "菲比");

    // 缺少触发词或空正文应报错。
    assert!(
        normalize_lorebook(&[PersonaLoreEntry {
            title: "无效".into(),
            keywords: vec!["".into()],
            content: "内容".into(),
            enabled: true,
        }])
        .is_err()
    );

    let mut persona: PersonaRecord = serde_json::from_value(serde_json::json!({
        "id": "11111111-1111-4111-8111-111111111111",
        "name": "菲比",
        "description": "",
        "system_prompt": "",
        "enabled": true,
        "avatar_filename": null,
        "portrait_filename": null,
        "reference_audio_filename": null,
        "reference_text": "",
        "language": "zh",
        "tts_provider": null,
        "voice_id": null,
        "revision": 1,
        "updated_at": "2026-12-25"
    }))
    .unwrap();
    persona.lorebook = entries;

    // 命中两条时，按命中关键词数量降序排列（修会+拉古那 命中 2 个排在 菲比 1 个之前），且忽略停用词条。
    let matched = persona.match_lorebook("菲比在拉古那的修会里做什么", 3);
    assert_eq!(matched.len(), 2);
    assert_eq!(matched[0].title, "隐海修会");
    assert_eq!(matched[1].title, "菲比");

    let hint = persona
        .format_lorebook_prompt("菲比在拉古那的修会里做什么")
        .unwrap();
    assert!(hint.starts_with("[世界观设定补充："));
    assert!(hint.contains("隐海修会：拉古那的教团组织"));
    assert!(hint.contains("菲比：共鸣解放会召唤金色星辉法阵"));
    assert!(!hint.contains("停用词条"));

    assert!(persona.format_lorebook_prompt("今天晚饭吃啥").is_none());
}

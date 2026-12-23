use nuono_runtime::core::platform::ActionTarget as LegacyActionTarget;
use nuono_runtime::domain::{
    DeliveryTarget, IdentityKind, IdentityRef, IdentityScheme, LegacyProjectionError, Platform,
};

fn identity(
    platform: Platform,
    kind: IdentityKind,
    scheme: IdentityScheme,
    value: &str,
    namespace: Option<&str>,
) -> IdentityRef {
    IdentityRef::new(platform, kind, scheme, value, namespace.map(str::to_owned)).unwrap()
}

fn numeric_identity(platform: Platform, kind: IdentityKind, value: &str) -> IdentityRef {
    let scheme = match platform {
        Platform::Discord => IdentityScheme::Snowflake,
        _ => IdentityScheme::Numeric,
    };
    identity(platform, kind, scheme, value, None)
}

fn actor_target(actor: IdentityRef) -> DeliveryTarget {
    DeliveryTarget::actor(actor).unwrap()
}

#[test]
fn legacy_projection_only_accepts_onebot_and_reports_overflow() {
    let telegram_target = actor_target(numeric_identity(
        Platform::Telegram,
        IdentityKind::User,
        "-42",
    ));
    assert!(matches!(
        LegacyActionTarget::try_from(telegram_target),
        Err(LegacyProjectionError::WrongPlatform {
            expected: Platform::OneBot,
            actual: Platform::Telegram,
        })
    ));

    let overflowing_target = actor_target(identity(
        Platform::OneBot,
        IdentityKind::User,
        IdentityScheme::Native,
        "9223372036854775808",
        None,
    ));
    assert!(matches!(
        LegacyActionTarget::try_from(overflowing_target),
        Err(LegacyProjectionError::NativeIdOverflow { value })
            if value == "9223372036854775808"
    ));

    let onebot_target = actor_target(identity(
        Platform::OneBot,
        IdentityKind::User,
        IdentityScheme::Native,
        "123",
        None,
    ));
    assert!(matches!(
        LegacyActionTarget::try_from(onebot_target),
        Ok(LegacyActionTarget::Private { user_id: 123 })
    ));
}

#[test]
fn old_import_paths_accept_domain_messages_without_conversion() {
    let wire = serde_json::json!({
        "type": "node",
        "data": {"messages": [
            {"type": "text", "data": {"text": "hello"}},
            {"type": "image", "data": {
                "source": {"type": "url", "value": "https://example.com/image.png"},
                "id": null
            }},
            {"type": "unknown", "data": {"kind": "custom", "data": {"key": 42}}}
        ]}
    });
    let message: nuono_domain::MessageSegment = serde_json::from_value(wire.clone()).unwrap();
    let old_path: nuono_runtime::core::model::MessageSegment = message.clone();
    let facade: nuono_runtime::domain::message::MessageSegment = old_path;
    assert_eq!(facade, message);
    assert_eq!(serde_json::to_value(facade).unwrap(), wire);
}

#[test]
fn onebot_conversion_produces_shared_domain_segments() {
    let onebot = nuono_plugin::onebot::MessageSegment::Reply {
        data: nuono_plugin::onebot::ReplyData {
            id: "18446744073709551615".to_owned(),
            ..Default::default()
        },
    };
    let segment: nuono_domain::MessageSegment = onebot.into();
    assert_eq!(
        segment,
        nuono_domain::MessageSegment::reply("18446744073709551615")
    );

    let enriched = nuono_plugin::onebot::MessageSegment::Reply {
        data: nuono_plugin::onebot::ReplyData {
            id: "42".to_owned(),
            text: Some("原消息正文".to_owned()),
            sender_id: Some("10086".to_owned()),
            images: vec!["https://example.com/quoted.png".to_owned()],
        },
    };
    let converted: nuono_domain::MessageSegment = enriched.into();
    assert_eq!(
        converted,
        nuono_domain::MessageSegment::Reply {
            message_id: "42".to_owned(),
            text: Some("原消息正文".to_owned()),
            sender_id: Some("10086".to_owned()),
            images: vec![nuono_domain::FileSource::Url(
                "https://example.com/quoted.png".to_owned()
            )],
        }
    );
}

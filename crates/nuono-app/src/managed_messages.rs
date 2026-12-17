//! Dashboard 手动发送消息与定时推送任务共用的消息结构与校验逻辑。
use crate::transport::RuntimeBotRoute;
use nuono_domain::{DeliveryTarget, FileSource, MessageSegment, OutboundAction};
use nuono_error::{NuonoError, Result};
use serde::{Deserialize, Serialize};

pub const MAX_MESSAGE_CHARS: usize = 2000;
/// 面板附带图片的 Base64 编码体最大字节数（约 8 MiB，对应约 6 MiB 原始图片）。
pub const MAX_IMAGE_BASE64_BYTES: usize = 8 * 1024 * 1024;
/// 面板附带图片外链最大字节数。
pub const MAX_IMAGE_URL_BYTES: usize = 2048;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MessageType {
    #[default]
    Text,
    Markdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ManagedMessage {
    #[schema(value_type = Object)]
    pub route: RuntimeBotRoute,
    #[schema(value_type = Object)]
    pub target: DeliveryTarget,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub message_type: MessageType,
    /// 可选附图来源：仅允许 `https://`、`http://` 外链或 `base64://` 编码图，禁止传入本地路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

pub fn validate_text(message: &str) -> Result<()> {
    if message.trim().is_empty() {
        return Err(NuonoError::Validation("消息内容不能为空".into()));
    }
    if message.chars().count() > MAX_MESSAGE_CHARS {
        return Err(NuonoError::Validation(format!(
            "消息内容不能超过 {MAX_MESSAGE_CHARS} 个字符"
        )));
    }
    Ok(())
}

pub fn validate_image(image: &str) -> Result<()> {
    let trimmed = image.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.chars().any(char::is_control) {
        return Err(NuonoError::Validation("图片地址包含非法控制字符".into()));
    }
    if let Some(encoded) = trimmed.strip_prefix("base64://") {
        if encoded.is_empty() {
            return Err(NuonoError::Validation("图片编码内容不能为空".into()));
        }
        if encoded.len() > MAX_IMAGE_BASE64_BYTES {
            return Err(NuonoError::Validation(
                "附带图片过大，请控制在 5 MiB 以内".into(),
            ));
        }
        return Ok(());
    }
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        if trimmed.len() > MAX_IMAGE_URL_BYTES {
            return Err(NuonoError::Validation("图片链接长度超过上限".into()));
        }
        url::Url::parse(trimmed).map_err(|_| NuonoError::Validation("图片链接格式无效".into()))?;
        return Ok(());
    }
    Err(NuonoError::Validation(
        "图片仅支持 http(s) 链接或本地上传（base64://）".into(),
    ))
}

impl ManagedMessage {
    pub fn validate(&self) -> Result<()> {
        let image = self
            .image
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let Some(img) = image {
            validate_image(img)?;
            if self.message.chars().count() > MAX_MESSAGE_CHARS {
                return Err(NuonoError::Validation(format!(
                    "消息内容不能超过 {MAX_MESSAGE_CHARS} 个字符"
                )));
            }
        } else {
            validate_text(&self.message)?;
        }
        for value in [
            &self.route.platform,
            &self.route.instance_id,
            &self.route.bot_self_id,
        ] {
            if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
                return Err(NuonoError::Validation(
                    "必须指定完整有效的平台、实例与机器人身份".into(),
                ));
            }
        }
        self.target
            .validate()
            .map_err(|error| NuonoError::Validation(error.to_string()))?;
        let platform = nuono_domain::Platform::parse(&self.route.platform);
        if self.target.platform().as_str() != platform.as_str() {
            return Err(NuonoError::Validation("消息目标与机器人平台不一致".into()));
        }
        Ok(())
    }

    pub fn action(&self) -> Result<OutboundAction> {
        self.validate()?;
        let mut segments = Vec::with_capacity(2);
        if !self.message.trim().is_empty() {
            let segment = match self.message_type {
                MessageType::Text => MessageSegment::text(&self.message),
                MessageType::Markdown => MessageSegment::Markdown {
                    content: self.message.clone(),
                },
            };
            segments.push(segment);
        }
        if let Some(img) = self
            .image
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            segments.push(MessageSegment::Image {
                source: FileSource::from_wire(img),
                id: None,
            });
        }
        Ok(OutboundAction::SendMessage {
            target: self.target.clone(),
            segments,
            reply_to: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dashboard_contract_preserves_native_targets_and_markdown() {
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../tests/fixtures/managed_messages.json")).unwrap();
        for case in cases {
            let request: ManagedMessage = serde_json::from_value(case["request"].clone()).unwrap();
            request.validate().unwrap();
            let OutboundAction::SendMessage {
                target, segments, ..
            } = request.action().unwrap()
            else {
                panic!("send")
            };
            assert_eq!(target, request.target);
            assert!(
                matches!(&segments[0], MessageSegment::Markdown {content} if content=="**hello**")
            );
        }
    }
    #[test]
    fn mismatched_platform_and_empty_route_are_rejected() {
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../tests/fixtures/managed_messages.json")).unwrap();
        let mut request: ManagedMessage =
            serde_json::from_value(cases[0]["request"].clone()).unwrap();
        request.route.platform = "discord".into();
        assert!(request.validate().is_err());
        request.route.platform = "onebot".into();
        request.route.instance_id.clear();
        assert!(request.validate().is_err());
    }

    #[test]
    fn image_attachments_support_url_and_base64_and_reject_local_paths() {
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../tests/fixtures/managed_messages.json")).unwrap();
        let mut request: ManagedMessage =
            serde_json::from_value(cases[0]["request"].clone()).unwrap();
        request.message.clear();
        request.image = Some("https://example.com/banner.png".into());
        let OutboundAction::SendMessage { segments, .. } = request.action().unwrap() else {
            panic!("send")
        };
        assert_eq!(segments.len(), 1);
        assert!(matches!(
            &segments[0],
            MessageSegment::Image {
                source: FileSource::Url(url),
                ..
            } if url == "https://example.com/banner.png"
        ));

        request.message = "公告正文".into();
        request.image = Some("base64://iVBORw0KGgo=".into());
        let OutboundAction::SendMessage { segments, .. } = request.action().unwrap() else {
            panic!("send")
        };
        assert_eq!(segments.len(), 2);

        request.image = Some("file:///etc/passwd".into());
        assert!(request.validate().is_err());
    }
}

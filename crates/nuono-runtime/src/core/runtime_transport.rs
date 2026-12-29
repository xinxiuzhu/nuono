use crate::core::RuntimeActionSink;
pub(crate) use nuono_plugin::core::runtime_transport::{SinkTransport, route_identity};
use serde_json::{Value, json};
use std::sync::Arc;

/// OneBot WebSocket 底层发送通道封装，统一承载单向发送、带回包查询与断连检测。
pub(crate) struct OneBotChannelSink {
    sender: tokio::sync::mpsc::Sender<nuono_app::transport::TransportFrame>,
    api_client: Arc<crate::core::ApiClient>,
}

impl OneBotChannelSink {
    pub(crate) fn new(
        sender: tokio::sync::mpsc::Sender<nuono_app::transport::TransportFrame>,
        api_client: Arc<crate::core::ApiClient>,
    ) -> Self {
        Self { sender, api_client }
    }
}

#[async_trait::async_trait]
impl RuntimeActionSink for OneBotChannelSink {
    async fn send_action(&self, action: Value) -> crate::error::Result<()> {
        self.sender
            .send(nuono_app::transport::TransportFrame::Text(
                action.to_string(),
            ))
            .await
            .map_err(|e| crate::error::NuonoError::Connection(e.to_string()))
    }

    async fn call_action(&self, action: Value) -> crate::error::Result<Value> {
        let name = action
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| crate::error::NuonoError::Validation("缺少 action 字段".into()))?;
        let params = action.get("params").cloned().unwrap_or_else(|| json!({}));
        self.api_client
            .call(name, params, &self.sender)
            .await
            .map_err(|error| crate::error::NuonoError::MessageSend(error.to_string()))
    }

    fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }

    async fn closed(&self) {
        self.sender.closed().await;
    }
}

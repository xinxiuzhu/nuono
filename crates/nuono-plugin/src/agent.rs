//! Agent 扩展工具与运行时子模块重导出。
//!
//! 顶层导出的类型是插件声明与实现 Agent 工具的标准接口；下方同时重导出应用层 Agent
//! 策略、注册表及执行子模块供宿主集成与插件测试使用。

pub mod account;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::error::{NuonoError, Result as NuonoResult};

pub use nuono_ai::tools::{ToolContext, ToolInputSchema};
pub use nuono_app::agent::contracts::{
    AgentContext, AgentNativeContext, AgentTool, AgentToolContext, AgentToolImage, AgentToolOutput,
    AutonomyLevel, MAX_TOOL_IMAGE_BYTES, MAX_TOOL_IMAGES, MAX_TOOL_MEDIA_BYTES, ToolExecution,
    ToolExecutionStatus, ToolParameter, ToolParameterType, ToolResource, ToolResourceMode,
    ToolRiskLevel, ToolScheduling,
};

/// 应用层 Agent 策略类型重导出。
pub use nuono_app::agent::AgentPolicy;
/// 供宿主集成与插件测试使用的工具注册表重导出。
pub use nuono_app::agent::tool::{BuiltinToolRegistry, ToolRegistry};
/// 应用层 Agent 编排与存储子模块重导出。
pub use nuono_app::agent::{
    children, execution, input, memory, policy, ports, run, runtime, store, tool,
};

type BoxToolFuture = Pin<Box<dyn Future<Output = NuonoResult<Value>> + Send>>;
type ErasedToolFn = Arc<dyn Fn(AgentToolContext, Value) -> BoxToolFuture + Send + Sync>;

fn schema_for_input<In: JsonSchema>() -> Value {
    let mut schema = schemars::generate::SchemaSettings::draft2020_12()
        .for_deserialize()
        .into_generator()
        .into_root_schema_for::<In>()
        .to_value();
    // JSON Value 及联合类型生成的 Schema 可能省略顶层 `type`，
    // 而模型函数调用参数 Schema 要求根节点必须声明为 `object`。
    if let Some(object) = schema.as_object_mut() {
        object
            .entry("type")
            .or_insert_with(|| Value::String("object".into()));
    }
    schema
}

/// 纯 Rust 强类型 Agent 工具封装，支持自动生成 JSON Schema 与编译期共享状态注入。
///
/// 实现 [`AgentTool`]，可直接通过 [`crate::MountedPlugin::with_tool`] 挂载到插件，
/// 无需过程宏或全局注册表。
#[derive(Clone)]
pub struct TypedTool {
    name: String,
    description: String,
    risk_level: ToolRiskLevel,
    timeout: Duration,
    scheduling: ToolScheduling,
    input_schema: Value,
    handler: ErasedToolFn,
}

impl std::fmt::Debug for TypedTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TypedTool")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("risk_level", &self.risk_level)
            .field("timeout", &self.timeout)
            .field("scheduling", &self.scheduling)
            .finish_non_exhaustive()
    }
}

impl TypedTool {
    /// 构造无状态的强类型 Agent 工具。
    ///
    /// 处理函数签名为 `async fn(ctx: C, input: In) -> NuonoResult<Out>`，其中 `C` 可为
    /// [`ToolContext`] 或 [`AgentToolContext`]。入参 JSON Schema 会根据 `In: JsonSchema` 自动生成。
    pub fn new<C, In, Out, F, Fut>(
        name: impl Into<String>,
        description: impl Into<String>,
        handler: F,
    ) -> Self
    where
        C: TryFrom<AgentToolContext> + Send + 'static,
        In: DeserializeOwned + JsonSchema + Send + 'static,
        Out: Serialize + Send + 'static,
        F: Fn(C, In) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = NuonoResult<Out>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        let erased: ErasedToolFn = Arc::new(move |ctx: AgentToolContext, input: Value| {
            let handler = handler.clone();
            Box::pin(async move {
                let input: In = serde_json::from_value(input)
                    .map_err(|_| NuonoError::Validation("工具参数无法转换为声明类型".into()))?;
                let ctx = C::try_from(ctx)
                    .map_err(|_| NuonoError::Validation("工具调用身份上下文无效".into()))?;
                let output = handler(ctx, input).await?;
                serde_json::to_value(output)
                    .map_err(|_| NuonoError::Validation("工具结果无法序列化".into()))
            })
        });
        Self {
            name: name.into(),
            description: description.into(),
            risk_level: ToolRiskLevel::ReadOnly,
            timeout: Duration::from_secs(3),
            scheduling: ToolScheduling::Exclusive,
            input_schema: schema_for_input::<In>(),
            handler: erased,
        }
    }

    /// 构造带共享状态 `S`（如 `Arc<AppState>`）的强类型 Agent 工具。
    ///
    /// 处理函数签名为 `async fn(state: S, ctx: C, input: In) -> NuonoResult<Out>`，
    /// 其中 `C` 可为 [`ToolContext`] 或 [`AgentToolContext`]。
    pub fn with_state<S, C, In, Out, F, Fut>(
        name: impl Into<String>,
        description: impl Into<String>,
        state: S,
        handler: F,
    ) -> Self
    where
        S: Clone + Send + Sync + 'static,
        C: TryFrom<AgentToolContext> + Send + 'static,
        In: DeserializeOwned + JsonSchema + Send + 'static,
        Out: Serialize + Send + 'static,
        F: Fn(S, C, In) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = NuonoResult<Out>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        let erased: ErasedToolFn = Arc::new(move |ctx: AgentToolContext, input: Value| {
            let handler = handler.clone();
            let state = state.clone();
            Box::pin(async move {
                let input: In = serde_json::from_value(input)
                    .map_err(|_| NuonoError::Validation("工具参数无法转换为声明类型".into()))?;
                let ctx = C::try_from(ctx)
                    .map_err(|_| NuonoError::Validation("工具调用身份上下文无效".into()))?;
                let output = handler(state, ctx, input).await?;
                serde_json::to_value(output)
                    .map_err(|_| NuonoError::Validation("工具结果无法序列化".into()))
            })
        });
        Self {
            name: name.into(),
            description: description.into(),
            risk_level: ToolRiskLevel::ReadOnly,
            timeout: Duration::from_secs(3),
            scheduling: ToolScheduling::Exclusive,
            input_schema: schema_for_input::<In>(),
            handler: erased,
        }
    }

    /// 设置工具风险等级（默认 [`ToolRiskLevel::ReadOnly`]）。
    pub fn with_risk(mut self, level: ToolRiskLevel) -> Self {
        self.risk_level = level;
        self
    }

    /// 设置单次工具调用超时时间（默认 3 秒）。
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// 设置工具并发调度策略（默认 [`ToolScheduling::Exclusive`]）。
    pub fn with_scheduling(mut self, scheduling: ToolScheduling) -> Self {
        self.scheduling = scheduling;
        self
    }

    /// 显式覆写自动生成的入参 JSON Schema。
    pub fn with_schema(mut self, schema: Value) -> Self {
        self.input_schema = schema;
        self
    }
}

#[async_trait]
impl AgentTool for TypedTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn risk_level(&self) -> ToolRiskLevel {
        self.risk_level
    }

    fn timeout(&self) -> Duration {
        self.timeout
    }

    fn input_schema(&self) -> Option<Value> {
        Some(self.input_schema.clone())
    }

    fn scheduling(&self, _ctx: &AgentContext, _input: &Value) -> ToolScheduling {
        self.scheduling.clone()
    }

    async fn call(&self, ctx: AgentToolContext, input: Value) -> NuonoResult<Value> {
        (self.handler)(ctx, input).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use serde_json::json;

    #[derive(Deserialize, JsonSchema)]
    struct EchoInput {
        query: String,
    }

    #[derive(Serialize)]
    struct EchoOutput {
        reply: String,
    }

    fn onebot_tool_ctx() -> AgentToolContext {
        let agent = AgentContext::from_runtime_event(
            10001,
            &json!({
                "post_type": "message",
                "message_type": "group",
                "user_id": 20002,
                "group_id": 30003,
                "raw_message": "hello"
            }),
        )
        .expect("valid runtime event");
        AgentToolContext::new(agent)
    }

    #[tokio::test]
    async fn typed_tool_generates_schema_and_injects_state() {
        async fn search(
            prefix: Arc<str>,
            ctx: ToolContext,
            input: EchoInput,
        ) -> NuonoResult<EchoOutput> {
            Ok(EchoOutput {
                reply: format!("{prefix}:{}:{}", ctx.actor.value(), input.query),
            })
        }

        let tool = TypedTool::with_state("search", "检索测试", Arc::<str>::from("kb"), search)
            .with_risk(ToolRiskLevel::LowRisk)
            .with_timeout(Duration::from_secs(7))
            .with_scheduling(ToolScheduling::concurrent([ToolResource::read("kb")]));

        assert_eq!(tool.name(), "search");
        assert_eq!(tool.description(), "检索测试");
        assert_eq!(tool.risk_level(), ToolRiskLevel::LowRisk);
        assert_eq!(tool.timeout(), Duration::from_secs(7));
        let schema = tool.input_schema().expect("schema");
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["query"].is_object());

        let result = tool
            .call(onebot_tool_ctx(), json!({"query": "rust"}))
            .await
            .expect("call succeeds");
        assert_eq!(result, json!({"reply": "kb:20002:rust"}));

        let err = tool
            .call(onebot_tool_ctx(), json!({"wrong": 1}))
            .await
            .expect_err("invalid input should fail");
        assert!(matches!(err, NuonoError::Validation(_)));
    }

    #[tokio::test]
    async fn stateless_typed_tool_works_without_macros() {
        async fn ping(_ctx: ToolContext, input: EchoInput) -> NuonoResult<EchoOutput> {
            Ok(EchoOutput { reply: input.query })
        }

        let tool = TypedTool::new("ping", "无状态回显", ping);
        assert_eq!(tool.risk_level(), ToolRiskLevel::ReadOnly);
        let result = tool
            .call(onebot_tool_ctx(), json!({"query": "ok"}))
            .await
            .expect("call succeeds");
        assert_eq!(result, json!({"reply": "ok"}));
    }
}

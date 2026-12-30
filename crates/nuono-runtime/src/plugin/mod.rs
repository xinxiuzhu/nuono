//! 编译进宿主程序的 Rust 插件接口约定与宿主侧加载封装。
pub use nuono_plugin::plugin::*;
pub mod source_loader;

use std::sync::{Arc, OnceLock};

/// 宿主侧持有的已发现插件实例，封装静态描述缓存与运行期挂载结果。
pub struct LoadedPlugin {
    plugin: Box<dyn Plugin>,
    descriptor: OnceLock<nuono_plugin::PluginDescriptor>,
    mounted: Option<nuono_plugin::MountedPlugin>,
}

impl LoadedPlugin {
    /// 封装任意实现 [`Plugin`] 的业务插件实例（惰性调用 `describe`，由宿主 panic 边界统一保护）。
    pub fn new(plugin: impl Plugin) -> Self {
        Self::from_boxed(Box::new(plugin))
    }

    /// 封装已装箱的动态分发插件实例。
    pub fn from_boxed(plugin: Box<dyn Plugin>) -> Self {
        Self {
            plugin,
            descriptor: OnceLock::new(),
            mounted: None,
        }
    }

    /// 测试辅助：构造已处于挂载态的插件实例。
    #[cfg(test)]
    pub(crate) fn with_mounted(plugin: impl Plugin, mounted: nuono_plugin::MountedPlugin) -> Self {
        Self {
            plugin: Box::new(plugin),
            descriptor: OnceLock::new(),
            mounted: Some(mounted),
        }
    }

    /// 返回当前插件缓存的静态描述符（首次访问时同步调用 `describe`）。
    pub fn descriptor(&self) -> &nuono_plugin::PluginDescriptor {
        self.descriptor.get_or_init(|| self.plugin.describe())
    }

    /// 清除缓存的静态描述符，使下一次读取按新激活周期重新调用 `describe`。
    pub(crate) fn reset_descriptor(&mut self) {
        self.descriptor = OnceLock::new();
    }

    pub fn name(&self) -> &str {
        &self.descriptor().id
    }

    pub fn display_name(&self) -> &str {
        self.descriptor().effective_display_name()
    }

    pub fn version(&self) -> &str {
        &self.descriptor().version
    }

    pub fn description(&self) -> &str {
        &self.descriptor().description
    }

    pub fn plugin_role(&self) -> PluginRole {
        self.descriptor().plugin_role
    }

    pub fn required_dependencies(&self) -> Vec<&'static str> {
        self.descriptor().required_dependencies.clone()
    }

    pub fn optional_dependencies(&self) -> Vec<&'static str> {
        self.descriptor().optional_dependencies.clone()
    }

    pub fn extensions(&self) -> nuono_host_ext::PluginExtensions {
        self.descriptor()
            .effective_extensions(self.mounted.as_ref())
    }

    pub fn account_merge(
        &self,
    ) -> Option<Arc<dyn nuono_app::account_merge::AccountMergeParticipant>> {
        nuono_host_ext::account_merge_from_descriptor(self.descriptor())
    }

    pub fn storage_declaration(
        &self,
    ) -> nuono_error::Result<nuono_host_ext::storage_manifest::PluginStorageDeclaration> {
        self.descriptor().effective_storage_declaration()
    }

    pub fn database_management(&self) -> Vec<nuono_host_ext::DatabaseTablePolicy> {
        self.descriptor().database_management.clone()
    }

    pub fn config_fields(&self) -> Vec<crate::core::PluginConfigField> {
        self.descriptor().config_fields.clone()
    }

    pub fn config_resources(
        &self,
    ) -> Vec<nuono_app::configuration_resources::ConfigurationResourceDefinition> {
        self.descriptor().config_resources.clone()
    }

    pub fn config_version(&self) -> i64 {
        self.descriptor().config_version
    }

    pub fn config_migration(
        &self,
    ) -> Option<Arc<dyn nuono_app::config_schema::ConfigurationMigration>> {
        self.descriptor().config_migration.clone()
    }

    pub fn secret_fields(&self) -> Vec<PluginSecretField> {
        self.descriptor().secret_fields.clone()
    }

    pub fn service_config(&self) -> nuono_plugin::ServicePolicy {
        self.descriptor().effective_service_policy()
    }

    pub fn help(&self) -> Option<nuono_plugin::help::PluginHelp> {
        self.descriptor().help.clone()
    }

    pub fn subscription_topics(&self) -> Vec<nuono_plugin::SubscriptionTopicSpec> {
        self.descriptor().subscription_topics.clone()
    }

    pub fn event_filter(&self) -> PluginEventFilter {
        self.descriptor().event_filter
    }

    pub fn message_listener(&self) -> Option<PluginMessageListener> {
        self.descriptor().message_listener.clone()
    }

    pub fn web_pages(&self) -> Vec<PluginWebPage> {
        self.descriptor().web_pages.clone()
    }

    pub fn web_routes(&self) -> Vec<PluginWebRoute> {
        if let Some(router) = self
            .mounted
            .as_ref()
            .and_then(|mounted| mounted.web_router.as_ref())
        {
            return router.routes();
        }
        self.descriptor().web_routes.clone()
    }

    pub fn commands(&self) -> Vec<crate::core::command::Command> {
        self.mounted
            .as_ref()
            .map(|mounted| mounted.commands.clone())
            .unwrap_or_default()
    }

    pub fn triggers(&self) -> Vec<crate::core::trigger::Trigger> {
        self.mounted
            .as_ref()
            .map(|mounted| mounted.triggers.clone())
            .unwrap_or_default()
    }

    pub fn tools(&self) -> Vec<Arc<dyn crate::agent::AgentTool>> {
        self.mounted
            .as_ref()
            .map(|mounted| mounted.tools.clone())
            .unwrap_or_default()
    }

    pub fn agent_skills(&self) -> Vec<PluginAgentSkill> {
        self.mounted
            .as_ref()
            .map(|mounted| mounted.agent_skills.clone())
            .unwrap_or_default()
    }

    pub async fn mount(&mut self, ctx: PluginContext) -> anyhow::Result<()> {
        let mounted = self.plugin.mount(ctx).await?;
        self.mounted = Some(mounted);
        Ok(())
    }

    /// 对当前已挂载实例执行声明与运行期挂载契约诊断。
    #[must_use]
    pub fn mount_diagnostics(&self) -> Vec<nuono_plugin::PluginDiagnostic> {
        let Some(mounted) = self.mounted.as_ref() else {
            return Vec::new();
        };
        mounted.diagnostics(self.descriptor())
    }

    pub async fn on_enable(&mut self) -> anyhow::Result<()> {
        if let Some(lifecycle) = self
            .mounted
            .as_mut()
            .and_then(|mounted| mounted.lifecycle.as_mut())
        {
            lifecycle.on_enable().await?;
        }
        Ok(())
    }

    pub async fn on_disable(&mut self) -> anyhow::Result<()> {
        if let Some(lifecycle) = self
            .mounted
            .as_mut()
            .and_then(|mounted| mounted.lifecycle.as_mut())
        {
            lifecycle.on_disable().await?;
        }
        Ok(())
    }

    pub async fn on_unload(&mut self) -> anyhow::Result<()> {
        if let Some(mut mounted) = self.mounted.take()
            && let Some(lifecycle) = mounted.lifecycle.as_mut()
        {
            lifecycle.on_unload().await?;
        }
        Ok(())
    }

    pub async fn on_config_changed(&mut self, config: &serde_json::Value) -> anyhow::Result<()> {
        if let Some(lifecycle) = self
            .mounted
            .as_mut()
            .and_then(|mounted| mounted.lifecycle.as_mut())
        {
            lifecycle.on_config_changed(config).await?;
        }
        Ok(())
    }

    pub async fn on_event(&self, event: &Event<'_>) -> anyhow::Result<PluginResponse> {
        if let Some(lifecycle) = self
            .mounted
            .as_ref()
            .and_then(|mounted| mounted.lifecycle.as_ref())
        {
            return Ok(lifecycle.on_event(event).await?);
        }
        Ok(PluginResponse::Continue)
    }

    pub async fn on_interaction(
        &self,
        event: &Event<'_>,
        interaction: &nuono_plugin::api::interaction::PluginInteraction,
    ) -> anyhow::Result<PluginResponse> {
        if let Some(lifecycle) = self
            .mounted
            .as_ref()
            .and_then(|mounted| mounted.lifecycle.as_ref())
        {
            return Ok(lifecycle.on_interaction(event, interaction).await?);
        }
        Ok(PluginResponse::Continue)
    }

    pub async fn on_message_listen(&self, event: &Event<'_>) -> anyhow::Result<PluginResponse> {
        if let Some(lifecycle) = self
            .mounted
            .as_ref()
            .and_then(|mounted| mounted.lifecycle.as_ref())
        {
            return Ok(lifecycle.on_message_listen(event).await?);
        }
        Ok(PluginResponse::Continue)
    }

    pub async fn on_message(
        &self,
        event: &Event<'_>,
        session_id: &str,
        callback_id: &str,
    ) -> anyhow::Result<PluginResponse> {
        if let Some(lifecycle) = self
            .mounted
            .as_ref()
            .and_then(|mounted| mounted.lifecycle.as_ref())
        {
            return Ok(lifecycle.on_message(event, session_id, callback_id).await?);
        }
        Ok(PluginResponse::Continue)
    }

    pub async fn status_metrics(
        &self,
        request: &nuono_plugin::status::PluginStatusRequest,
    ) -> anyhow::Result<Vec<nuono_plugin::status::PluginStatusMetric>> {
        if let Some(lifecycle) = self
            .mounted
            .as_ref()
            .and_then(|mounted| mounted.lifecycle.as_ref())
        {
            return Ok(lifecycle.status_metrics(request).await?);
        }
        Ok(Vec::new())
    }

    pub async fn handle_web_request(&self, req: &PluginWebRequest) -> PluginWebResponse {
        if let Some(router) = self
            .mounted
            .as_ref()
            .and_then(|mounted| mounted.web_router.as_ref())
        {
            return router.handle(req).await;
        }
        PluginWebResponse::NotFound
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn event_filter_combines_and_matches_post_types() {
        let all = PluginEventFilter::ALL;
        assert!(all.accepts("message") && all.accepts("notice") && all.accepts("unknown"));

        let messages_only = PluginEventFilter::MESSAGES;
        assert!(messages_only.accepts("message"));
        assert!(!messages_only.accepts("notice"));

        let combined = PluginEventFilter::MESSAGES | PluginEventFilter::NOTICES;
        assert!(combined.accepts("message") && combined.accepts("notice"));
        assert!(!combined.accepts("request"));

        // 非 ALL 的过滤器不接收未知 post_type；NONE 不接收任何事件。
        assert!(!combined.accepts("something_new"));
        assert!(!PluginEventFilter::NONE.accepts("message"));
    }

    #[tokio::test]
    async fn task_scope_shutdown_aborts_and_awaits_tasks() {
        let scope = PluginTaskScope::new("TestPlugin");
        let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        for _ in 0..3 {
            let entered = entered.clone();
            scope.spawn("blocked", async move {
                entered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // 永不主动结束：只能靠 shutdown 的 abort 收束。
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                }
            });
        }

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            entered.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "三个任务都应已进入运行态"
        );

        // abort + await 都要发生： shutdown 能在测试时限内返回即证明任务被收束。
        scope.shutdown().await;
        // 可重复调用。
        scope.shutdown().await;
    }

    #[tokio::test]
    async fn task_scope_catches_task_panic() {
        let scope = PluginTaskScope::new("TestPlugin");
        scope.spawn("panicky", async {
            panic!("boom");
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        // 宿主侧 catch_unwind：任务 panic 不外溢，shutdown 正常返回。
        scope.shutdown().await;
    }

    #[test]
    fn plugin_secret_canonical_key_namespaces_and_validates() {
        assert_eq!(
            plugin_secret_canonical_key("weather", "captcha_api_key").unwrap(),
            "plugin.weather.captcha_api_key"
        );
        // 空值与危险字符必须拒绝，绝不能被静默改名造成碰撞。
        assert!(plugin_secret_canonical_key("", "k").is_err());
        assert!(plugin_secret_canonical_key("weather", "").is_err());
        assert!(plugin_secret_canonical_key("bad name", "k").is_err());
        assert!(plugin_secret_canonical_key("bad..name", "k").is_err());
        assert!(plugin_secret_canonical_key(".weather", "k").is_err());
        assert!(plugin_secret_canonical_key("weather", "bad:key").is_err());
        // 允许的字符：ASCII 字母数字、`-`、`_`；`.` 被排除保证 `plugin.<name>.<key>` 无歧义。
        assert_eq!(
            plugin_secret_canonical_key("my-plugin", "api_key_1").unwrap(),
            "plugin.my-plugin.api_key_1"
        );
    }

    #[tokio::test]
    async fn private_secret_store_roundtrip_is_namespaced_but_not_schema_declared() {
        let db = crate::test_support::test_db(2).await;
        db.sync_plugin("DemoPlugin", "1", &serde_json::json!({}))
            .await
            .unwrap();
        let store = PluginSecretStore::new(db.clone(), "DemoPlugin", vec![]);

        store
            .set_private("account_42_token", "private-token")
            .await
            .unwrap();
        assert_eq!(
            store
                .get_private("account_42_token")
                .await
                .unwrap()
                .as_deref(),
            Some("private-token")
        );
        assert_eq!(
            db.get_secret("plugin.DemoPlugin.account_42_token")
                .await
                .unwrap()
                .as_deref(),
            Some("private-token")
        );
        assert!(store.set_private("bad.key", "value").await.is_err());

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn secret_store_roundtrip_and_undeclared_access_denied() {
        let db = crate::test_support::test_db(2).await;
        db.sync_plugin("weather", "1", &serde_json::json!({}))
            .await
            .unwrap();
        let store = PluginSecretStore::new(
            db.clone(),
            "weather",
            vec![PluginSecretField::new(
                "captcha_api_key",
                "验证码 API Key",
                "用于验证码服务",
            )],
        );

        // 未声明 key 的读写删必须报错——store 只能访问本插件已声明字段。
        assert!(store.get("nope").await.is_err());
        assert!(store.set("nope", "v").await.is_err());
        assert!(store.delete("nope").await.is_err());

        // 已声明字段默认不存在。
        assert_eq!(store.get("captcha_api_key").await.unwrap(), None);

        // set -> get 走 `plugin.<name>.<key>` canonical key，落库到 runtime_secrets。
        store.set("captcha_api_key", "sk-abc").await.unwrap();
        assert_eq!(
            store.get("captcha_api_key").await.unwrap().as_deref(),
            Some("sk-abc")
        );
        assert_eq!(
            db.get_secret("plugin.weather.captcha_api_key")
                .await
                .unwrap()
                .as_deref(),
            Some("sk-abc")
        );

        // 空值等价删除，避免残留空串被当作已配置。
        store.set("captcha_api_key", "  ").await.unwrap();
        assert_eq!(store.get("captcha_api_key").await.unwrap(), None);

        store.set("captcha_api_key", "sk-2").await.unwrap();
        store.delete("captcha_api_key").await.unwrap();
        assert_eq!(store.get("captcha_api_key").await.unwrap(), None);

        db.shutdown().await.unwrap();
    }
}

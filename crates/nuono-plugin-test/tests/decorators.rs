//! 纯 Rust 两段式插件与 `ConfigSchema` 三件套集成测试。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nuono_plugin::prelude::*;
use nuono_plugin::serde_json::json;
use nuono_plugin_test::{TestBot, TestHost, group_event};
use serde::{Deserialize, Serialize};

#[derive(Default)]
struct CounterState {
    count: AtomicUsize,
}

#[derive(Default)]
struct ComposablePlugin {
    state: Arc<CounterState>,
}

async fn bump(CmdState(state): CmdState<Arc<CounterState>>) -> CommandResult {
    state.count.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

async fn noop() -> CommandResult {
    Ok(())
}

#[async_trait]
impl Plugin for ComposablePlugin {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("ComposablePlugin", "0.1.0", "组合式插件测试")
            .config::<DemoConfig>()
            .event_filter(PluginEventFilter::MESSAGES)
    }

    async fn mount(&self, _ctx: PluginContext) -> Result<MountedPlugin> {
        let group = CommandGroup::with_state(self.state.clone())
            .command_with("bump", bump, |c| c.priority(4).block(false))
            .command("noop", noop);
        Ok(MountedPlugin::new().with_group(group))
    }
}

#[derive(Debug, Default, Serialize, Deserialize, ConfigSchema)]
#[serde(default)]
struct DemoConfig {
    /// 城市名
    #[config(default = "北京")]
    city: String,
    /// 每日限额
    #[config(default = 10)]
    daily_limit: i64,
    /// 是否启用
    enabled: bool,
    /// 标签列表
    tags: Vec<String>,
}

#[tokio::test]
async fn two_phase_plugin_mounts_stateful_commands_and_preserves_descriptor() {
    let plugin = ComposablePlugin::default();
    let desc = plugin.describe();
    assert_eq!(desc.id, "ComposablePlugin");
    assert_eq!(desc.version, "0.1.0");
    assert_eq!(desc.event_filter, PluginEventFilter::MESSAGES);
    assert_eq!(desc.config_fields.len(), 4);

    let host = TestHost::new().unwrap();
    let mounted = plugin
        .mount(host.context(&desc.id, json!({})).unwrap())
        .await
        .unwrap();
    let test = TestBot::new().in_group(1);
    let event = group_event(1, 2, "bump");
    for _ in 0..3 {
        test.call_command(&mounted, "bump", &event).await.unwrap();
    }
    test.call_command(&mounted, "noop", &event).await.unwrap();
    assert_eq!(plugin.state.count.load(Ordering::SeqCst), 3);
}

#[test]
fn config_schema_derive_provides_all_three_helpers() {
    let schema = DemoConfig::get_schema();
    assert_eq!(schema.len(), 4);

    let defaults = DemoConfig::default_value();
    assert_eq!(defaults["city"], "北京");
    assert_eq!(defaults["daily_limit"], 10);
    assert_eq!(defaults["enabled"], false);
    assert_eq!(defaults["tags"], json!([]));

    let parsed = DemoConfig::from_value(&json!({"city": "上海", "enabled": true})).unwrap();
    assert_eq!(parsed.city, "上海");
    assert_eq!(parsed.daily_limit, 10);
    assert!(parsed.enabled);
    assert!(parsed.tags.is_empty());
}

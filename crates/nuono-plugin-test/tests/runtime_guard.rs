//! 验证 TestBot 测试在测试自身的 Tokio 运行时上执行本地 SDK 回调。
use nuono_plugin::prelude::*;
use nuono_plugin::serde_json::json;
use nuono_plugin_test::TestHost;

#[derive(Default)]
struct RuntimeProbe;

struct RuntimeLifecycle;

#[async_trait]
impl MountedLifecycle for RuntimeLifecycle {
    async fn on_event(&self, _: &Event) -> NuonoResult<PluginResponse> {
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        })
        .await
        .map_err(|e| NuonoError::Internal(e.to_string()))?;
        Ok(PluginResponse::Continue)
    }
}

#[async_trait]
impl Plugin for RuntimeProbe {
    fn describe(&self) -> PluginDescriptor {
        PluginDescriptor::new("runtime-probe", "0.1.0", "host runtime probe")
    }

    async fn mount(&self, _ctx: PluginContext) -> NuonoResult<MountedPlugin> {
        Ok(MountedPlugin::new().with_lifecycle(RuntimeLifecycle))
    }
}

#[tokio::test]
async fn local_callback_uses_test_runtime() {
    let plugin = RuntimeProbe;
    let desc = plugin.describe();
    assert_eq!(desc.id, "runtime-probe");
    let host = TestHost::new().unwrap();
    let mounted = plugin
        .mount(host.context(&desc.id, json!({})).unwrap())
        .await
        .unwrap();
    let message = nuono_plugin_test::group_event(123, 456, "probe");
    assert!(matches!(
        mounted
            .lifecycle
            .as_ref()
            .unwrap()
            .on_event(&Event::new(&message))
            .await
            .unwrap(),
        PluginResponse::Continue
    ));
}

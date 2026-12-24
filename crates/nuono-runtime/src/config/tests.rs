//! 进程配置加载、校验、分层热更新与落盘脱敏单元测试。

use super::manager::reject_startup_field_changes;
use super::*;

#[test]
fn image_output_defaults_for_legacy_config_and_is_a_runtime_setting() {
    use nuono_app::image_output::ImageOutputFormat;
    let legacy: NuonoConfig = toml::from_str(BOOTSTRAP_TEMPLATE).unwrap();
    assert_eq!(legacy.image_output, ImageOutputSettings::default());
    let mut old_json = serde_json::to_value(&legacy).unwrap();
    old_json.as_object_mut().unwrap().remove("image_output");
    let restored: NuonoConfig = serde_json::from_value(old_json).unwrap();
    assert_eq!(restored.image_output, ImageOutputSettings::default());

    let mut next = legacy.clone();
    next.image_output.format = ImageOutputFormat::Jpeg;
    next.image_output.jpeg_quality = 95;
    assert!(next.validate().is_ok());
    assert!(reject_startup_field_changes(&legacy, &next).is_ok());
}

#[test]
fn full_config_validates_image_output_quality_for_both_formats() {
    use nuono_app::image_output::ImageOutputFormat;
    let mut config = NuonoConfig::default();
    for format in [ImageOutputFormat::Png, ImageOutputFormat::Jpeg] {
        config.image_output.format = format;
        for quality in [1, 80, 100] {
            config.image_output.jpeg_quality = quality;
            assert!(config.validate().is_ok());
        }
        for quality in [0, 101, u8::MAX] {
            config.image_output.jpeg_quality = quality;
            let errors = config.validate().unwrap_err();
            assert!(errors.iter().any(|error| error.contains("JPEG 质量")));
            // 启动引导阶段跳过运行期配置校验，推迟到挂载数据库后再统一校验。
            assert!(config.validate_bootstrap().is_ok());
        }
    }
}

#[test]
fn localization_defaults_to_chinese_and_accepts_only_supported_settings() {
    use nuono_app::localization::Locale;
    let legacy: NuonoConfig = toml::from_str(BOOTSTRAP_TEMPLATE).unwrap();
    assert_eq!(legacy.localization.default_locale, Locale::ZhCn);
    for locale in Locale::ALL {
        let setting: LocalizationConfig = serde_json::from_value(serde_json::json!({
            "default_locale": locale.as_str()
        }))
        .unwrap();
        assert_eq!(setting.default_locale, locale);
        let mut next = legacy.clone();
        next.localization = setting;
        assert!(reject_startup_field_changes(&legacy, &next).is_ok());
    }
    for value in ["", "fr", "en-US", "default", "EN"] {
        assert!(
            serde_json::from_value::<LocalizationConfig>(serde_json::json!({
                "default_locale": value
            }))
            .is_err()
        );
    }
}

#[test]
fn build_config_defaults_and_rejects_invalid_incremental_value() {
    let default: NuonoConfig = toml::from_str(BOOTSTRAP_TEMPLATE).unwrap();
    assert!(default.build.incremental);
    let mut legacy: toml::Value = toml::from_str(BOOTSTRAP_TEMPLATE).unwrap();
    legacy.as_table_mut().unwrap().remove("build");
    let legacy: NuonoConfig = legacy.try_into().unwrap();
    assert!(legacy.build.incremental);
    assert!(toml::from_str::<BuildConfig>("").unwrap().incremental);
    let disabled: NuonoConfig =
        toml::from_str(&BOOTSTRAP_TEMPLATE.replace("incremental = true", "incremental = false"))
            .unwrap();
    assert!(!disabled.build.incremental);
    assert!(
        toml::from_str::<NuonoConfig>(
            &BOOTSTRAP_TEMPLATE.replace("incremental = true", "incremental = \"yes\"")
        )
        .is_err()
    );
}

#[test]
fn build_config_load_reads_only_build_and_never_rewrites_user_file() {
    let dir = std::env::temp_dir().join(format!("nuono-build-config-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("nuono.toml");
    assert_eq!(load_build_config(&path).unwrap(), BuildConfig::default());
    assert!(!path.exists());

    let content = "# user configuration\n[database]\nurl = 123\n[telegram]\nenabled = true\n[build]\ndatabase = \"sqlite\"\nincremental = false\nobscura = true\ntimeout_mins = 90\njobs = 2\nopt_level = 2\nlto = \"off\"\ndebug = 0\ncodegen_units = 16\n";
    std::fs::write(&path, content).unwrap();
    let parsed = load_build_config(&path).unwrap();
    assert_eq!(parsed.database.as_deref(), Some("sqlite"));
    assert!(!parsed.incremental);
    assert!(parsed.obscura);
    assert_eq!(parsed.timeout_mins, Some(90));
    assert_eq!(
        parsed.effective_timeout(),
        Some(std::time::Duration::from_secs(90 * 60))
    );
    assert_eq!(parsed.jobs, Some(2));
    assert_eq!(parsed.opt_level.as_deref(), Some("2"));
    assert_eq!(parsed.lto.as_deref(), Some("off"));
    assert_eq!(parsed.debug.as_deref(), Some("0"));
    assert_eq!(parsed.codegen_units, Some(16));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), content);

    std::fs::write(&path, "[build]\nincremental = \"yes\"\n").unwrap();
    assert!(
        load_build_config(&path)
            .unwrap_err()
            .to_string()
            .contains("nuono.toml")
    );
    std::fs::write(&path, "[build]\njobs = 0\n").unwrap();
    assert!(
        load_build_config(&path)
            .unwrap_err()
            .to_string()
            .contains("build.jobs")
    );
    std::fs::write(&path, "[build]\ncodegen-units = 0\n").unwrap();
    assert!(
        load_build_config(&path)
            .unwrap_err()
            .to_string()
            .contains("build.codegen_units")
    );
    std::fs::write(&path, " \n").unwrap();
    assert_eq!(load_build_config(&path).unwrap(), BuildConfig::default());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn runtime_snapshot_update_cannot_change_build_settings() {
    let previous = NuonoConfig::default();
    let mut next = previous.clone();
    next.build.incremental = false;
    assert!(reject_startup_field_changes(&previous, &next).is_err());
}

#[test]
fn bootstrap_ensure_creates_private_template_and_keeps_existing_files() {
    let dir = std::env::temp_dir().join(format!("nuono-bootstrap-{}", uuid::Uuid::new_v4()));
    let path = dir.join("nested/nuono.toml");
    assert!(ensure_bootstrap_config(&path).unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), BOOTSTRAP_TEMPLATE);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    for content in [
        "",
        "# user configuration\n[build]\nincremental = true\n",
        "# user configuration\n[build]\nincremental = false\n",
    ] {
        std::fs::write(&path, content).unwrap();
        assert!(!ensure_bootstrap_config(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn empty_bootstrap_file_uses_defaults_without_rewriting_it() {
    let dir = std::env::temp_dir().join(format!("nuono-bootstrap-empty-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let path = dir.join("nuono.toml");
    tokio::fs::write(&path, " \n").await.unwrap();
    let config = NuonoConfig::load_bootstrap(Some(path.clone()))
        .await
        .unwrap();
    assert!(config.build.incremental);
    assert_eq!(config.database.url, "sqlite://data/db/nuono.db?mode=rwc");
    assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), " \n");
    tokio::fs::remove_dir_all(dir).await.unwrap();
}

#[test]
fn database_backends_validate_with_sqlite_default_and_optional_postgres() {
    let mut config = NuonoConfig::default();
    assert_eq!(config.database.url, "sqlite://data/db/nuono.db?mode=rwc");
    for url in [
        "postgres://nuono:nuono@127.0.0.1:5432/nuono",
        "postgresql://nuono:nuono@127.0.0.1:5432/nuono",
        "sqlite://data/db/nuono.db?mode=rwc",
        "sqlite::memory:",
        ":memory:",
    ] {
        config.database.url = url.into();
        assert!(config.validate_bootstrap().is_ok(), "{url}");
        assert!(config.validate().is_ok(), "{url}");
    }
    config.database.url = "mysql://localhost/nuono".into();
    assert!(config.validate_bootstrap().is_err());
    assert!(config.validate().is_err());
    for url in ["sqlite://file:nuono.db", "sqlite://nuono.db?vfs=custom"] {
        config.database.url = url.into();
        assert!(config.validate_bootstrap().is_err(), "{url}");
        assert!(config.validate().is_err(), "{url}");
    }
}

#[test]
fn bootstrap_validation_skips_module_checks_that_full_validation_keeps() {
    let mut config = NuonoConfig::default();
    config.telegram.enabled = true;
    // 启动引导期数据库里的 token 还没读回，启用中的模块不能在这里报错。
    assert!(config.validate_bootstrap().is_ok());
    // 完整校验仍然要求启用中的模块提供密钥。
    assert!(config.validate().is_err());

    config.host = "not an ip".to_string();
    assert!(config.validate_bootstrap().is_err());
}

#[tokio::test]
async fn missing_config_generates_bootstrap_template_and_keeps_user_files() {
    let dir = std::env::temp_dir().join(format!("nuono-config-{}", rand::random::<u64>()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let path = dir.join("nuono.toml");

    // 首次启动生成 bootstrap 最小模板：只含启动参数，且解析回有效配置。
    let config = NuonoConfig::load_bootstrap(Some(path.clone()))
        .await
        .unwrap();
    assert_eq!(config.host, "127.0.0.1");
    assert_eq!(config.port, 9923);
    assert_eq!(config.database.url, "sqlite://data/db/nuono.db?mode=rwc");
    assert!(config.build.incremental);
    assert_eq!(config.upstream.reconnect_interval_secs, 5);
    let content = tokio::fs::read_to_string(&path).await.unwrap();
    assert!(content.contains("bootstrap 配置"));
    assert!(content.contains("[build]"));
    assert!(!content.contains("[upstream]"));
    assert!(
        !content
            .lines()
            .any(|line| line.trim_start().starts_with("level ="))
    );
    let parsed: NuonoConfig = toml::from_str(&content).unwrap();
    assert!(parsed.validate_bootstrap().is_ok());
    assert_eq!(parsed.host, config.host);
    assert_eq!(parsed.port, config.port);
    assert_eq!(parsed.log.level, "INFO");
    assert_eq!(parsed.log.output, vec!["stdout", "file"]);
    assert!(!parsed.log.module);
    assert_eq!(parsed.database.url, config.database.url);
    assert_eq!(parsed.build, config.build);
    assert_eq!(parsed.upstream.reconnect_interval_secs, 5);
    assert_eq!(parsed.upstream.heartbeat_timeout_secs, 30);

    // 已有用户文件原样解析、绝不改写。
    let user = NuonoConfig {
        port: 8080,
        database: DatabaseConfig {
            url: "postgres://configured-user:configured-password@127.0.0.1:5432/existing".into(),
            max_connections: 7,
        },
        build: BuildConfig {
            incremental: false,
            ..BuildConfig::default()
        },
        ..NuonoConfig::default()
    };
    user.save(&path).await.unwrap();
    let before = tokio::fs::read_to_string(&path).await.unwrap();
    let reloaded = NuonoConfig::load_bootstrap(Some(path.clone()))
        .await
        .unwrap();
    assert_eq!(reloaded.port, 8080);
    assert_eq!(reloaded.database.url, user.database.url);
    assert_eq!(reloaded.database.max_connections, 7);
    assert!(!reloaded.build.incremental);
    assert_eq!(
        tokio::fs::read_to_string(&path).await.unwrap(),
        before,
        "bootstrap 加载不得改写已有用户文件"
    );

    tokio::fs::remove_dir_all(dir).await.unwrap();
}

#[test]
fn qq_official_defaults_are_stable_and_apply_when_deserializing() {
    let default = QqOfficialConfig::default();
    assert!(!default.enabled);
    assert_eq!(default.api_base_url, "https://api.sgroup.qq.com");
    assert_eq!(
        default.token_url,
        "https://bots.qq.com/app/getAppAccessToken"
    );
    assert_eq!(default.intents, 100_663_296);
    assert_eq!(default.connection_mode, "websocket");
    assert_eq!(default.environment, "production");

    let config: NuonoConfig = serde_json::from_value(serde_json::json!({
        "host": "127.0.0.1",
        "port": 9923,
        "log": { "level": "INFO", "output": ["stdout"], "module": false },
        "database": { "url": "postgres://nuono:nuono@127.0.0.1:5432/test", "max_connections": 1 }
    }))
    .unwrap();
    assert_eq!(config.qq_official.intents, 100_663_296);
    assert_eq!(config.qq_official.connection_mode, "websocket");
    assert_eq!(config.qq_official.environment, "production");
    assert!(config.log.show_receive);
    assert!(config.log.show_send);
    assert_eq!(config.log.message_preview_chars, 400);

    let explicit: QqOfficialConfig =
        serde_json::from_value(serde_json::json!({ "intents": 33_554_432 })).unwrap();
    assert_eq!(explicit.intents, 33_554_432);
}

#[test]
fn telemetry_config_honors_configured_outputs() {
    let mut config = NuonoConfig::default();
    config.log.output = vec!["stdout".to_string()];
    let telemetry = config.telemetry_config();
    assert!(telemetry.console_output);
    assert!(!telemetry.file_output);

    config.log.output = vec!["file".to_string()];
    let telemetry = config.telemetry_config();
    assert!(!telemetry.console_output);
    assert!(telemetry.file_output);
}

#[test]
fn message_preview_chars_is_clamped_during_deserialization() {
    let mut value = serde_json::to_value(NuonoConfig::default()).unwrap();
    value["log"]["message_preview_chars"] = serde_json::json!(1);
    let config: NuonoConfig = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(config.log.message_preview_chars, 20);

    value["log"]["message_preview_chars"] = serde_json::json!(10_000);
    let config: NuonoConfig = serde_json::from_value(value).unwrap();
    assert_eq!(config.log.message_preview_chars, 4_000);
}

#[test]
fn plugin_store_defaults_to_official_without_overriding_explicit_sources() {
    let default = PluginStoreConfig::default();
    let missing: PluginStoreConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(default.index_url, None);
    assert_eq!(
        default.effective_index_url(),
        OFFICIAL_PLUGIN_STORE_INDEX_URL
    );
    assert_eq!(missing.index_url, None);
    assert_eq!(
        missing.effective_index_url(),
        OFFICIAL_PLUGIN_STORE_INDEX_URL
    );

    let cleared: PluginStoreConfig = serde_json::from_str(r#"{"index_url":null}"#).unwrap();
    assert_eq!(cleared.index_url, None);
    assert_eq!(
        cleared.effective_index_url(),
        OFFICIAL_PLUGIN_STORE_INDEX_URL
    );
    let round_trip: PluginStoreConfig =
        serde_json::from_value(serde_json::to_value(cleared).unwrap()).unwrap();
    assert_eq!(round_trip.index_url, None);

    let custom: PluginStoreConfig =
        serde_json::from_str(r#"{"index_url":"https://example.com/extensions.json"}"#).unwrap();
    assert_eq!(
        custom.index_url.as_deref(),
        Some("https://example.com/extensions.json")
    );
    assert_eq!(
        custom.effective_index_url(),
        "https://example.com/extensions.json"
    );
}

#[test]
fn plugin_store_index_accepts_https_without_credentials() {
    let mut config = NuonoConfig::default();
    for address in [
        "http://example.com/catalog.json",
        "https://user:pass@example.com/catalog.json",
        "https://example.com/catalog.json#fragment",
        "https://example.com/ca\ttalog.json",
    ] {
        config.plugin_store.index_url = Some(address.into());
        assert!(
            config
                .validate()
                .unwrap_err()
                .iter()
                .any(|error| error.contains("plugin_store.index_url"))
        );
    }
    config.plugin_store.index_url = Some("https://example.com/catalog.json".into());
    assert!(config.validate().is_ok());
    let serialized = serde_json::to_value(&config).unwrap();
    let round_trip: NuonoConfig = serde_json::from_value(serialized).unwrap();
    assert_eq!(
        round_trip.plugin_store.index_url,
        config.plugin_store.index_url
    );
}

#[test]
fn plugin_store_mirror_and_proxy_validate_and_normalize() {
    let mut config = NuonoConfig::default();
    for bad_mirror in [
        "http://gh-proxy.org",
        "https://user:pass@gh-proxy.org",
        "https://gh-proxy.org?foo=bar",
        "https://gh-proxy.org#frag",
        "https://gh-proxy.org/ bad",
    ] {
        config.plugin_store.github_mirror = Some(bad_mirror.into());
        assert!(
            config
                .validate()
                .unwrap_err()
                .iter()
                .any(|error| error.contains("plugin_store.github_mirror")),
            "mirror should fail validation: {bad_mirror}"
        );
    }
    config.plugin_store.github_mirror = Some("https://gh-proxy.org/".into());
    assert!(config.validate().is_ok());
    assert_eq!(
        config.plugin_store.effective_github_mirror(),
        Some("https://gh-proxy.org")
    );

    for bad_proxy in [
        "socks5://127.0.0.1:7890",
        "http://user:pass@127.0.0.1:7890",
        "http://127.0.0.1:7890/path",
        "http://127.0.0.1:7890?x=1",
        "http://127.0.0.1:7890#frag",
    ] {
        config.plugin_store.proxy_url = Some(bad_proxy.into());
        assert!(
            config
                .validate()
                .unwrap_err()
                .iter()
                .any(|error| error.contains("plugin_store.proxy_url")),
            "proxy should fail validation: {bad_proxy}"
        );
    }
    config.plugin_store.proxy_url = Some("http://127.0.0.1:7890".into());
    assert!(config.validate().is_ok());
    assert_eq!(
        config.plugin_store.effective_proxy_url(),
        Some("http://127.0.0.1:7890")
    );
}

#[test]
fn validation_reports_concrete_security_and_network_errors() {
    let mut cfg = NuonoConfig {
        host: "not an ip".to_string(),
        ..NuonoConfig::default()
    };
    cfg.security.max_failed_attempts = 0;
    cfg.security.trusted_proxy_cidrs = vec!["bad-cidr".to_string()];
    cfg.qq_official.connection_mode = "polling".to_string();
    cfg.qq_official.environment = "staging".to_string();
    let errors = cfg.validate().unwrap_err().join(" | ");
    assert!(errors.contains("host"));
    assert!(errors.contains("max_failed_attempts"));
    assert!(errors.contains("trusted_proxy_cidrs"));
    assert!(errors.contains("qq_official.connection_mode"));
    assert!(errors.contains("qq_official.environment"));
}

#[tokio::test]
async fn update_never_persists_secrets_to_toml() {
    let dir = std::env::temp_dir().join(format!("nuono-config-{}", rand::random::<u64>()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let config_path = dir.join("runtime.toml");
    NuonoConfig::default().save(&config_path).await.unwrap();

    let manager = ConfigManager::load(Some(config_path.clone()))
        .await
        .unwrap();
    let mut updated = manager.get().await;
    updated.security.ws_token = "ws-secret".to_string();
    updated.telegram.token = Some("tg-secret".to_string());
    updated.ai.api_key = Some("sk-secret".to_string());
    updated.qq_official.app_secret = Some("qq-secret".to_string());
    updated.metrics.token = Some("metrics-secret".to_string());
    manager.update(updated).await.unwrap();

    let raw = tokio::fs::read_to_string(&config_path).await.unwrap();
    for leaked in [
        "ws-secret",
        "tg-secret",
        "sk-secret",
        "qq-secret",
        "metrics-secret",
    ] {
        assert!(!raw.contains(leaked), "secret {leaked} 泄露到了 nuono.toml");
    }

    // 内存快照仍保留 secret，运行期功能不受影响。
    let live = manager.get().await;
    assert_eq!(live.security.ws_token, "ws-secret");
    assert_eq!(live.ai.api_key.as_deref(), Some("sk-secret"));

    tokio::fs::remove_dir_all(dir).await.unwrap();
}

#[tokio::test]
async fn mail_validation_requires_fields_when_enabled() {
    let mut config = NuonoConfig::default();
    config.mail.enabled = true;
    config.mail.smtp_host = String::new();
    config.mail.smtp_username = String::new();
    config.mail.from_address = String::new();

    let result = config.validate();
    assert!(result.is_err());
    let errors = result.unwrap_err().join("; ");
    assert!(errors.contains("mail.smtp_host"));
    assert!(errors.contains("mail.smtp_username"));
    assert!(errors.contains("mail.from_address"));
}

#[test]
fn mail_validation_accepts_complete_smtp_configuration() {
    let mut config = NuonoConfig::default();
    config.mail.enabled = true;
    config.mail.smtp_host = "smtp.example.com".into();
    config.mail.smtp_username = "user".into();
    config.mail.from_address = "from@example.com".into();
    assert!(config.validate().is_ok());
}

#[tokio::test]
async fn mail_validation_accepts_disabled_with_empty_fields() {
    let mut config = NuonoConfig::default();
    config.mail.enabled = false;
    config.mail.smtp_host = String::new();
    config.mail.smtp_username = String::new();
    config.mail.from_address = String::new();

    assert!(config.validate().is_ok());
}

#[tokio::test]
async fn mail_validation_rejects_invalid_port_and_encryption() {
    let mut config = NuonoConfig::default();
    config.mail.enabled = true;
    config.mail.smtp_host = "smtp.example.com".to_string();
    config.mail.smtp_port = 0;
    config.mail.smtp_username = "user".to_string();
    config.mail.from_address = "from@example.com".to_string();
    config.mail.encryption = "invalid".to_string();

    let result = config.validate();
    assert!(result.is_err());
    let errors = result.unwrap_err().join("; ");
    assert!(errors.contains("mail.smtp_port"));
    assert!(errors.contains("mail.encryption"));
}

#[tokio::test]
async fn mail_validation_rejects_malformed_from_address() {
    let mut config = NuonoConfig::default();
    config.mail.enabled = true;
    config.mail.smtp_host = "smtp.example.com".to_string();
    config.mail.smtp_username = "user".to_string();
    config.mail.from_address = "not-an-email".to_string();

    let result = config.validate();
    assert!(result.is_err());
    let errors = result.unwrap_err().join("; ");
    assert!(errors.contains("mail.from_address"));
}

#[tokio::test]
async fn mail_smtp_password_is_not_persisted() {
    let dir = std::env::temp_dir().join(format!("nuono_test_{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let config_path = dir.join("nuono.toml");

    let mut config = NuonoConfig::default();
    config.mail.smtp_password = Some("secret123".to_string());

    let manager = ConfigManager::for_test(config.clone(), config_path.clone());
    manager.update(config.clone()).await.unwrap();

    let content = tokio::fs::read_to_string(&config_path).await.unwrap();
    assert!(!content.contains("secret123"));

    let reloaded: NuonoConfig = toml::from_str(&content).unwrap();
    assert!(reloaded.mail.smtp_password.is_none());

    tokio::fs::remove_dir_all(dir).await.unwrap();
}

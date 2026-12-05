//! 站长管理的插件字段级自定义开放策略（在插件 SDK 声明的 `user_scoped` / `group_scoped` 上限内逐项收紧）。
use crate::{
    Database,
    error::{NuonoError, Result},
};
use sea_orm::{ConnectionTrait, Statement};
use std::collections::{BTreeSet, HashMap};

const POLICY_KEY_PREFIX: &str = "plugin.override_field_policy.";

/// 插件字段级个人/群覆盖开放策略。
///
/// 采用「默认跟随插件声明、显式记录关闭项」的黑名单语义：
/// - 列表为空时表示插件声明支持的字段全部向对应对象开放；
/// - 将某字段键加入 `disabled_user_fields` 或 `disabled_group_fields` 后，对应对象不再能覆盖该字段，历史覆盖在运行时自动回落到站点默认。
#[derive(
    Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema,
)]
#[serde(deny_unknown_fields)]
pub struct PluginOverrideFieldPolicy {
    /// 站长禁止个人自定义的字段键列表。
    #[serde(default)]
    pub disabled_user_fields: Vec<String>,
    /// 站长禁止群管理员自定义的字段键列表。
    #[serde(default)]
    pub disabled_group_fields: Vec<String>,
}

impl PluginOverrideFieldPolicy {
    pub fn storage_key(plugin_id: &str) -> String {
        format!("{POLICY_KEY_PREFIX}{plugin_id}")
    }

    pub fn parse(raw: Option<&str>) -> Result<Self> {
        let Some(raw) = raw else {
            return Ok(Self::default());
        };
        let parsed: Self = serde_json::from_str(raw).map_err(|error| {
            NuonoError::ConfigValidation(format!("字段开放策略格式无效: {error}"))
        })?;
        Ok(parsed.normalized())
    }

    pub fn is_empty(&self) -> bool {
        self.disabled_user_fields.is_empty() && self.disabled_group_fields.is_empty()
    }

    pub fn allows_user_field(&self, key: &str) -> bool {
        !self.disabled_user_fields.iter().any(|item| item == key)
    }

    pub fn allows_group_field(&self, key: &str) -> bool {
        !self.disabled_group_fields.iter().any(|item| item == key)
    }

    pub fn validate(&self) -> Result<()> {
        for key in self
            .disabled_user_fields
            .iter()
            .chain(&self.disabled_group_fields)
        {
            if key.is_empty()
                || key.len() > 128
                || key
                    .bytes()
                    .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
            {
                return Err(NuonoError::Validation(format!(
                    "字段开放策略包含无效字段键: {key}"
                )));
            }
        }
        Ok(())
    }

    pub fn normalized(self) -> Self {
        let normalize = |items: Vec<String>| {
            items
                .into_iter()
                .map(|key| key.trim().to_owned())
                .filter(|key| !key.is_empty())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        };
        Self {
            disabled_user_fields: normalize(self.disabled_user_fields),
            disabled_group_fields: normalize(self.disabled_group_fields),
        }
    }

    pub fn to_storage_json(&self) -> Result<Option<String>> {
        self.validate()?;
        let normalized = self.clone().normalized();
        if normalized.is_empty() {
            return Ok(None);
        }
        let serialized = serde_json::to_string(&normalized)?;
        if serialized.len() > crate::portable::MAX_CELL_BYTES {
            return Err(NuonoError::ConfigValidation(
                "字段开放策略超过单值 8 MiB 限制".into(),
            ));
        }
        Ok(Some(serialized))
    }
}

pub(crate) async fn load_on(
    connection: &impl ConnectionTrait,
    plugin_id: &str,
) -> Result<PluginOverrideFieldPolicy> {
    let key = PluginOverrideFieldPolicy::storage_key(plugin_id);
    let row = connection
        .query_one_raw(Statement::from_sql_and_values(
            connection.get_database_backend(),
            "SELECT value_json FROM nuono_global_configs WHERE key = $1",
            [key.into()],
        ))
        .await?;
    let raw = row
        .map(|row| row.try_get::<String>("", "value_json"))
        .transpose()?;
    PluginOverrideFieldPolicy::parse(raw.as_deref())
}

pub(crate) async fn load_all_on(
    connection: &impl ConnectionTrait,
) -> Result<HashMap<String, PluginOverrideFieldPolicy>> {
    let rows = connection
        .query_all_raw(Statement::from_sql_and_values(
            connection.get_database_backend(),
            "SELECT key, value_json FROM nuono_global_configs WHERE key LIKE $1",
            [format!("{POLICY_KEY_PREFIX}%").into()],
        ))
        .await?;
    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        let key: String = row.try_get("", "key")?;
        let raw: String = row.try_get("", "value_json")?;
        if let Some(plugin_id) = key.strip_prefix(POLICY_KEY_PREFIX) {
            map.insert(
                plugin_id.to_owned(),
                PluginOverrideFieldPolicy::parse(Some(&raw))?,
            );
        }
    }
    Ok(map)
}

pub(crate) async fn save_on(
    tx: &impl ConnectionTrait,
    plugin_id: &str,
    policy: &PluginOverrideFieldPolicy,
    now_ms: i64,
) -> Result<()> {
    let key = PluginOverrideFieldPolicy::storage_key(plugin_id);
    match policy.to_storage_json()? {
        Some(encoded) => {
            tx.execute_raw(Statement::from_sql_and_values(
                tx.get_database_backend(),
                "INSERT INTO nuono_global_configs (key, value_json, value_version, revision, created_at_ms, updated_at_ms) VALUES ($1, $2, 1, 1, $3, $3) ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, revision = nuono_global_configs.revision + 1, updated_at_ms = excluded.updated_at_ms",
                [key.into(), encoded.into(), now_ms.into()],
            ))
            .await?;
        }
        None => {
            delete_on(tx, plugin_id).await?;
        }
    }
    Ok(())
}

pub(crate) async fn delete_on(tx: &impl ConnectionTrait, plugin_id: &str) -> Result<()> {
    let key = PluginOverrideFieldPolicy::storage_key(plugin_id);
    tx.execute_raw(Statement::from_sql_and_values(
        tx.get_database_backend(),
        "DELETE FROM nuono_global_configs WHERE key = $1",
        [key.into()],
    ))
    .await?;
    Ok(())
}

impl Database {
    pub async fn plugin_override_field_policy(
        &self,
        plugin_id: &str,
    ) -> Result<PluginOverrideFieldPolicy> {
        load_on(self.orm(), plugin_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_normalize_and_lookup_work_for_both_scopes() {
        assert_eq!(
            PluginOverrideFieldPolicy::parse(None).unwrap(),
            PluginOverrideFieldPolicy::default()
        );
        let policy = PluginOverrideFieldPolicy {
            disabled_user_fields: vec!["b".into(), "a".into(), "a".into(), " ".into()],
            disabled_group_fields: vec!["auto_listen_enabled".into()],
        }
        .normalized();
        assert_eq!(policy.disabled_user_fields, vec!["a", "b"]);
        assert!(!policy.allows_user_field("a"));
        assert!(policy.allows_user_field("c"));
        assert!(!policy.allows_group_field("auto_listen_enabled"));
        assert!(policy.allows_group_field("a"));

        let raw = policy.to_storage_json().unwrap().unwrap();
        assert_eq!(
            PluginOverrideFieldPolicy::parse(Some(&raw)).unwrap(),
            policy
        );
        assert_eq!(
            PluginOverrideFieldPolicy::default()
                .to_storage_json()
                .unwrap(),
            None
        );
    }

    #[test]
    fn rejects_invalid_field_keys_and_unknown_json_fields() {
        let bad = PluginOverrideFieldPolicy {
            disabled_user_fields: vec!["bad key".into()],
            disabled_group_fields: vec![],
        };
        assert!(bad.validate().is_err());
        assert!(PluginOverrideFieldPolicy::parse(Some(r#"{"unknown":[]}"#)).is_err());
    }
}

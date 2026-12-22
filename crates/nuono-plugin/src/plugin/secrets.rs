//! 插件受控 secret 声明、规范化与作用域存储。

use crate::db::Database;

// ── 插件 secret 声明、规范化与作用域存储 ──
//
// secret（token、外部账号凭据等）是插件可声明、但只允许宿主命名空间化的托管值。插件用
// `secret_fields()` 声明插件内唯一的 key，宿主把它规范化为 `plugin.<plugin_name>.<key>`
// 存进 `runtime_secrets`；插件通过 `PluginContext::secrets` 用本地 key 存取，不接触全局键。
// 未声明字段的读写删必须报错，避免插件互读或读到其它插件的凭据。

/// 插件向宿主声明的一个 secret 字段。
///
/// `key` 是插件内唯一的字段名；宿主将其规范化为 `plugin.<plugin_name>.<key>` 存入
/// [`Database`] 的 `runtime_secrets`。`title`/`description` 供 Dashboard 展示，
/// `required` 表示该字段必须被设置。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginSecretField {
    /// 插件内唯一的字段 key（只允许 ASCII 字母数字、`-`、`_`）。
    pub key: String,
    /// 展示标题。
    pub title: String,
    /// 展示说明。
    pub description: String,
    /// 是否必填。
    #[serde(default)]
    pub required: bool,
}

impl PluginSecretField {
    pub fn new(
        key: impl Into<String>,
        title: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            key: key.into(),
            title: title.into(),
            description: description.into(),
            required: false,
        }
    }

    /// 标记为必填。
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }
}

/// 宿主侧产物：一个 secret 字段的全局唯一 canonical key 与其展示信息。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginSecretSchema {
    pub plugin_name: String,
    /// 规范键：`plugin.<plugin_name>.<field_key>`。
    pub key: String,
    pub title: String,
    pub description: String,
    pub required: bool,
}

/// 校验插件名 / 字段 key 是否可作为安全组件。
///
/// 只允许非空 ASCII 字母数字、`-`、`_`。这是一条硬约束：`.` 被排除，因此
/// `plugin.<name>.<key>` 可被无歧义解析，插件名或字段 key 也无法构造出跨插件键或目录穿越
/// 类键。空值一律拒绝——绝不允许静默改名（例如去掉前导点）造成碰撞。
pub fn validate_plugin_secret_component(component: &str) -> crate::error::Result<()> {
    if component.is_empty() {
        return Err(crate::error::NuonoError::Validation(
            "插件 secret 组件不能为空".into(),
        ));
    }
    if let Some(bad) = component
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '-' || *c == '_'))
    {
        return Err(crate::error::NuonoError::Validation(format!(
            "插件 secret 组件含非法字符 {bad:?}；只允许 ASCII 字母数字、`-`、`_`"
        )));
    }
    Ok(())
}

/// 生成插件 secret 的全局唯一 canonical key：`plugin.<plugin_name>.<field_key>`。
///
/// 插件名与字段 key 只允许安全字符，空值或非法字符直接报错，不会静默改名。
pub fn plugin_secret_canonical_key(
    plugin_name: &str,
    field_key: &str,
) -> crate::error::Result<String> {
    validate_plugin_secret_component(plugin_name)?;
    validate_plugin_secret_component(field_key)?;
    Ok(format!("plugin.{plugin_name}.{field_key}"))
}

/// 插件作用域的 secret 存取器。
///
/// `get` / `set` / `delete` 访问通过 [`crate::PluginDescriptor::secret_fields`] 声明的字段；
/// `get_private` / `set_private` / `delete_private` 保存插件内部凭据，不公开到配置表单。
/// 内部把字段 key 规范化为 `plugin.<plugin_name>.<key>` 落到 [`Database`]，插件无需也不应
/// 传完整 canonical key。空值写入沿用删除语义（见 [`Database::set_secret`]）。
#[derive(Clone)]
pub struct PluginSecretStore {
    db: Database,
    plugin_name: String,
    allowed: std::collections::BTreeSet<String>,
}

impl std::fmt::Debug for PluginSecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginSecretStore")
            .field("plugin_name", &self.plugin_name)
            .field("allowed_count", &self.allowed.len())
            .finish_non_exhaustive()
    }
}

impl PluginSecretStore {
    /// 构造插件作用域的 secret 存取器。
    ///
    /// 只能由宿主用**已验证**的 snapshot（经 [`crate::PluginDescriptor::secret_fields`] 提取并校验后）构造，
    /// 构造入口供宿主适配器使用；普通插件通过 [`crate::PluginContext::secrets`] 获得实例。
    /// 传入未验证字段是宿主内部的编程错误，debug 构建下直接 panic 以尽早暴露。
    pub fn new(
        db: impl nuono_app::plugin_data::PluginDataStore + 'static,
        plugin_name: impl Into<String>,
        fields: Vec<PluginSecretField>,
    ) -> Self {
        #[cfg(debug_assertions)]
        {
            let plugin_name = plugin_name.into();
            for field in &fields {
                plugin_secret_canonical_key(&plugin_name, &field.key)
                    .expect("PluginSecretStore 不能被未验证字段构造");
            }
            Self {
                db: Database::new(db),
                plugin_name,
                allowed: fields.into_iter().map(|f| f.key).collect(),
            }
        }
        #[cfg(not(debug_assertions))]
        {
            let allowed = fields.into_iter().map(|f| f.key).collect();
            Self {
                db: Database::new(db),
                plugin_name: plugin_name.into(),
                allowed,
            }
        }
    }

    fn private_key(&self, field_key: &str) -> crate::error::Result<String> {
        plugin_secret_canonical_key(&self.plugin_name, field_key)
    }

    /// 私有 secret 只允许插件内部使用，不出现在 secret schema 或 Dashboard 状态中。
    pub async fn get_private(&self, field_key: &str) -> crate::error::Result<Option<String>> {
        let canonical = self.private_key(field_key)?;
        self.db.get_secret(&canonical).await
    }

    /// 使用与业务事务相同的连接读取私有密钥。
    /// 读取能看到本事务尚未提交的写入，并保留插件键校验。
    /// 持有写事务时请用它，而不是再借另一条连接。
    pub async fn get_private_in_transaction(
        &self,
        transaction: &crate::db::Transaction,
        field_key: &str,
    ) -> crate::error::Result<Option<String>> {
        let canonical = self.private_key(field_key)?;
        transaction.get_secret(&canonical).await
    }

    pub async fn set_private(&self, field_key: &str, value: &str) -> crate::error::Result<()> {
        let canonical = self.private_key(field_key)?;
        self.db.set_secret(&canonical, value).await
    }

    /// 在 `ctx.db().begin()` 事务中与业务行原子写入私有密钥。
    /// 插件命名空间与键校验与 [`Self::set_private`] 相同。
    /// 丢弃或回滚事务也会回滚该密钥。
    pub async fn set_private_in_transaction(
        &self,
        transaction: &crate::db::Transaction,
        field_key: &str,
        value: &str,
    ) -> crate::error::Result<()> {
        let canonical = self.private_key(field_key)?;
        transaction.set_secret(&canonical, value).await
    }

    pub async fn delete_private(&self, field_key: &str) -> crate::error::Result<()> {
        let canonical = self.private_key(field_key)?;
        self.db.delete_secret(&canonical).await
    }

    /// 字段 key 是否被本插件声明。
    fn validate_key(&self, field_key: &str) -> crate::error::Result<String> {
        if !self.allowed.contains(field_key) {
            return Err(crate::error::NuonoError::PermissionDenied(format!(
                "插件未声明 secret 字段: {field_key}"
            )));
        }
        plugin_secret_canonical_key(&self.plugin_name, field_key)
    }

    /// 读取字段值；不存在或为空时返回 `None`。
    pub async fn get(&self, field_key: &str) -> crate::error::Result<Option<String>> {
        let canonical = self.validate_key(field_key)?;
        self.db.get_secret(&canonical).await
    }

    /// 写入字段值；空值等价于删除。
    pub async fn set(&self, field_key: &str, value: &str) -> crate::error::Result<()> {
        let canonical = self.validate_key(field_key)?;
        self.db.set_secret(&canonical, value).await
    }

    /// 删除字段值。
    pub async fn delete(&self, field_key: &str) -> crate::error::Result<()> {
        let canonical = self.validate_key(field_key)?;
        self.db.delete_secret(&canonical).await
    }

    /// 本插件声明的字段 key 列表。
    pub fn field_keys(&self) -> impl Iterator<Item = &str> {
        self.allowed.iter().map(String::as_str)
    }
}

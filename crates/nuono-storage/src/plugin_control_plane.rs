//! 插件控制面只读快照与稀疏目标覆盖缓存。
//!
//! 将事件热路径上的配置读取与数据库写操作彻底解耦：
//! - 全站插件策略、字段覆盖策略、准入范围与全局配置在单次只读事务内批量加载为不可变 `PluginSiteSnapshot`；
//! - 群级与个人级覆盖按目标懒加载并保存在有界 LRU 缓存中，空覆盖目标共享同一静态只读空表；
//! - 所有控制面写路径提交后递增失效代次（epoch）并清空缓存，读回填仅在代次未变时写入，
//!   彻底杜绝「读旧快照 → 并发写提交失效 → 旧快照反写污染缓存」的竞态。

use std::collections::{BTreeMap, HashMap};
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicU64, Ordering},
};

use nuono_app::plugin_role::PluginRole;
use nuono_app::plugin_scope::PluginAccessScope;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, QueryFilter, QueryOrder, Statement,
    TransactionTrait,
};

use crate::{
    Database,
    entity::{plugin_overrides, plugin_scope_targets, plugins},
    error::{NuonoError, Result},
    plugin_overrides::{Override, OverrideTarget},
    plugins::{PluginConfiguration, PluginOverrideFieldPolicy},
};

/// 稀疏目标覆盖缓存上限（按最近使用淘汰）。
const OVERRIDE_CACHE_CAPACITY: usize = 4_096;

/// 单个插件在站点控制面快照中的解析条目。
#[derive(Debug, Clone)]
pub struct PluginSiteEntry {
    pub policy: plugins::Model,
    pub field_policy: PluginOverrideFieldPolicy,
    pub configuration: PluginConfiguration,
    pub scope: PluginAccessScope,
}

/// 站点快照中单个插件的加载状态。
///
/// 单插件配置 JSON 损坏或引用的密钥缺失时仅隔离该插件，不影响站点其余健康插件。
#[derive(Debug, Clone)]
pub enum PluginSiteRecord {
    Ready(Arc<PluginSiteEntry>),
    Broken(String),
}

/// 全站插件策略、准入范围与全局配置的不可变只读快照。
#[derive(Debug)]
pub struct PluginSiteSnapshot {
    /// 每次成功从数据库加载快照单调递增，供上层配置管理器做 O(1) 缓存命中校验。
    pub version: u64,
    pub plugins: HashMap<String, PluginSiteRecord>,
    /// 是否有任意非服务插件在群聊维度设置了受限准入范围。
    pub any_restricted_group_scope: bool,
    /// 是否有任意非服务插件在私聊维度设置了受限准入范围。
    pub any_restricted_direct_scope: bool,
    /// 是否有任意非服务插件开放了群级配置覆盖。
    pub any_group_overrides_allowed: bool,
    /// 是否有任意非服务插件开放了个人级配置覆盖。
    pub any_user_overrides_allowed: bool,
}

/// 目标级覆盖缓存中单插件条目的加载状态。
#[derive(Debug, Clone)]
pub enum PluginOverrideRecord {
    Ready(Override),
    Broken(String),
}

/// 目标级覆盖表别名（按 `plugin_id` 索引）。
pub type TargetOverridesMap = HashMap<String, PluginOverrideRecord>;

#[derive(Debug, Default)]
struct OverrideLruInner {
    tick: u64,
    by_key: HashMap<OverrideTarget, (u64, Arc<TargetOverridesMap>)>,
    by_tick: BTreeMap<u64, OverrideTarget>,
}

/// 与所有 `Database` 克隆共享的插件控制面内存缓存。
#[derive(Debug)]
pub(crate) struct PluginControlPlaneCache {
    site_epoch: AtomicU64,
    next_snapshot_version: AtomicU64,
    site_snapshot: RwLock<Option<Arc<PluginSiteSnapshot>>>,
    override_epoch: AtomicU64,
    override_capacity: usize,
    overrides: Mutex<OverrideLruInner>,
    empty_overrides: Arc<TargetOverridesMap>,
}

impl PluginControlPlaneCache {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            site_epoch: AtomicU64::new(1),
            next_snapshot_version: AtomicU64::new(1),
            site_snapshot: RwLock::new(None),
            override_epoch: AtomicU64::new(1),
            override_capacity: OVERRIDE_CACHE_CAPACITY,
            overrides: Mutex::new(OverrideLruInner::default()),
            empty_overrides: Arc::new(HashMap::new()),
        })
    }

    /// 失效全站快照及所有目标级覆盖缓存。
    pub(crate) fn invalidate_all(&self) {
        self.site_epoch.fetch_add(1, Ordering::AcqRel);
        self.override_epoch.fetch_add(1, Ordering::AcqRel);
        *self
            .site_snapshot
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let mut guard = self.overrides.lock().unwrap_or_else(|e| e.into_inner());
        guard.by_key.clear();
        guard.by_tick.clear();
    }

    /// 仅失效指定群或用户的目标级覆盖缓存，不影响站点快照与其他会话目标。
    pub(crate) fn invalidate_target(&self, target: OverrideTarget) {
        self.override_epoch.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.overrides.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((tick, _)) = guard.by_key.remove(&target) {
            guard.by_tick.remove(&tick);
        }
    }

    fn get_site(&self) -> Option<Arc<PluginSiteSnapshot>> {
        self.site_snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn store_site_if_current(&self, epoch_before: u64, snapshot: Arc<PluginSiteSnapshot>) {
        let mut guard = self
            .site_snapshot
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if self.site_epoch.load(Ordering::Acquire) == epoch_before {
            *guard = Some(snapshot);
        }
    }

    fn get_overrides(&self, target: OverrideTarget) -> Option<Arc<TargetOverridesMap>> {
        let mut guard = self.overrides.lock().unwrap_or_else(|e| e.into_inner());
        let (old_tick, value) = {
            let entry = guard.by_key.get(&target)?;
            (entry.0, Arc::clone(&entry.1))
        };
        guard.tick = guard.tick.wrapping_add(1);
        let new_tick = guard.tick;
        guard.by_tick.remove(&old_tick);
        guard.by_tick.insert(new_tick, target);
        if let Some(entry) = guard.by_key.get_mut(&target) {
            entry.0 = new_tick;
        }
        Some(value)
    }

    fn store_overrides_if_current(
        &self,
        epoch_before: u64,
        target: OverrideTarget,
        value: Arc<TargetOverridesMap>,
    ) {
        let mut guard = self.overrides.lock().unwrap_or_else(|e| e.into_inner());
        if self.override_epoch.load(Ordering::Acquire) != epoch_before {
            return;
        }
        if let Some((old_tick, _)) = guard.by_key.remove(&target) {
            guard.by_tick.remove(&old_tick);
        }
        while guard.by_key.len() >= self.override_capacity {
            if let Some((_, oldest_key)) = guard.by_tick.pop_first() {
                guard.by_key.remove(&oldest_key);
            } else {
                break;
            }
        }
        guard.tick = guard.tick.wrapping_add(1);
        let tick = guard.tick;
        guard.by_key.insert(target, (tick, value));
        guard.by_tick.insert(tick, target);
    }

    #[cfg(test)]
    pub(crate) fn overrides_len(&self) -> usize {
        self.overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_key
            .len()
    }
}

/// 从批量预加载的插件密钥表中还原 JSON 对象中的 `$secret` 引用，避免逐条 SQL 往返。
fn hydrate_secrets_from_map(
    plugin: &str,
    values: &mut serde_json::Map<String, serde_json::Value>,
    secrets: &HashMap<(String, String), Vec<u8>>,
) -> Result<()> {
    for (field, value) in values.iter_mut() {
        if let Some(key) = value
            .as_object()
            .and_then(|map| map.get("$secret"))
            .and_then(serde_json::Value::as_str)
        {
            if !key.starts_with(&format!("plugin.{plugin}.config."))
                || !key.ends_with(&format!(".{field}"))
            {
                return Err(NuonoError::ConfigValidation("配置密钥引用归属无效".into()));
            }
            let Some(bytes) = secrets.get(&(plugin.to_owned(), key.to_owned())) else {
                return Err(NuonoError::ConfigValidation("配置密钥引用缺失".into()));
            };
            let decoded = String::from_utf8(bytes.clone())
                .map_err(|_| NuonoError::ConfigValidation("配置密钥编码无效".into()))?;
            *value = decoded.into();
        }
    }
    Ok(())
}

impl Database {
    /// 主动失效插件控制面全站快照与目标级覆盖缓存。
    pub fn invalidate_plugin_control_plane(&self) {
        self.plugin_control_plane.invalidate_all();
    }

    /// 主动失效指定群或用户的插件覆盖缓存。
    pub fn invalidate_plugin_overrides_for(&self, target: OverrideTarget) {
        self.plugin_control_plane.invalidate_target(target);
    }

    /// 获取全站插件控制面只读快照；命中缓存时零数据库查询、零事务、零 JSON 解析。
    pub async fn plugin_site_snapshot(&self) -> Result<Arc<PluginSiteSnapshot>> {
        if let Some(cached) = self.plugin_control_plane.get_site() {
            return Ok(cached);
        }
        let epoch_before = self.plugin_control_plane.site_epoch.load(Ordering::Acquire);
        let snapshot = self
            .timed("plugin_site_snapshot", "nuono_plugins", async {
                let tx = if self.backend() == DbBackend::Postgres {
                    self.orm()
                        .begin_with_config(
                            Some(sea_orm::IsolationLevel::RepeatableRead),
                            Some(sea_orm::AccessMode::ReadOnly),
                        )
                        .await?
                } else {
                    self.orm().begin().await?
                };
                let policies = plugins::Entity::find().all(&tx).await?;
                let mut field_policies =
                    crate::plugins::override_field_policy::load_all_on(&tx).await?;
                let scope_targets = plugin_scope_targets::Entity::find()
                    .order_by_asc(plugin_scope_targets::Column::Id)
                    .all(&tx)
                    .await?;
                let need_secrets = policies
                    .iter()
                    .any(|policy| policy.config_json.contains("$secret"));
                let secrets = if need_secrets {
                    let rows = tx
                        .query_all_raw(Statement::from_string(
                            self.backend(),
                            "SELECT key, owner_plugin_id, value FROM nuono_runtime_secrets WHERE owner_plugin_id IS NOT NULL",
                        ))
                        .await?;
                    let mut map = HashMap::with_capacity(rows.len());
                    for row in rows {
                        let key: String = row.try_get("", "key")?;
                        let owner: String = row.try_get("", "owner_plugin_id")?;
                        let value: Vec<u8> = row.try_get("", "value")?;
                        map.insert((owner, key), value);
                    }
                    map
                } else {
                    HashMap::new()
                };
                tx.commit().await?;

                let mut targets_by_plugin: HashMap<String, Vec<plugin_scope_targets::Model>> =
                    HashMap::new();
                for target in scope_targets {
                    targets_by_plugin
                        .entry(target.plugin_id.clone())
                        .or_default()
                        .push(target);
                }

                let mut entries = HashMap::with_capacity(policies.len());
                let mut any_restricted_group_scope = false;
                let mut any_restricted_direct_scope = false;
                let mut any_group_overrides_allowed = false;
                let mut any_user_overrides_allowed = false;

                for policy in policies {
                    let plugin_id = policy.plugin_id.clone();
                    let field_policy = field_policies.remove(&plugin_id).unwrap_or_default();
                    let target_rows = targets_by_plugin
                        .get(&plugin_id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let scope = crate::plugin_scopes::assemble_scope(&policy, target_rows);
                    let is_service = policy.plugin_role == PluginRole::Service.as_str();
                    if !is_service {
                        if scope.group_scope != nuono_app::plugin_scope::PluginScopeMode::All
                            || !scope.denied_group_ids.is_empty()
                        {
                            any_restricted_group_scope = true;
                        }
                        if scope.direct_scope != nuono_app::plugin_scope::PluginScopeMode::All
                            || !scope.denied_user_ids.is_empty()
                        {
                            any_restricted_direct_scope = true;
                        }
                        if policy.allow_group_overrides {
                            any_group_overrides_allowed = true;
                        }
                        if policy.allow_user_overrides {
                            any_user_overrides_allowed = true;
                        }
                    }

                    let parsed = (|| -> Result<PluginConfiguration> {
                        let mut values = serde_json::from_str(&policy.config_json)?;
                        if policy.config_json.contains("$secret") {
                            hydrate_secrets_from_map(&plugin_id, &mut values, &secrets)?;
                        }
                        let service = serde_json::from_str(&policy.service_config_json)?;
                        Ok(PluginConfiguration {
                            values,
                            service,
                            revision: policy.revision,
                            config_version: policy.config_version,
                        })
                    })();

                    let record = match parsed {
                        Ok(configuration) => PluginSiteRecord::Ready(Arc::new(PluginSiteEntry {
                            policy,
                            field_policy,
                            configuration,
                            scope,
                        })),
                        Err(error) => PluginSiteRecord::Broken(error.to_string()),
                    };
                    entries.insert(plugin_id, record);
                }

                let version = self
                    .plugin_control_plane
                    .next_snapshot_version
                    .fetch_add(1, Ordering::Relaxed);
                Ok::<_, NuonoError>(Arc::new(PluginSiteSnapshot {
                    version,
                    plugins: entries,
                    any_restricted_group_scope,
                    any_restricted_direct_scope,
                    any_group_overrides_allowed,
                    any_user_overrides_allowed,
                }))
            })
            .await?;

        self.plugin_control_plane
            .store_site_if_current(epoch_before, Arc::clone(&snapshot));
        Ok(snapshot)
    }

    /// 批量读取指定群或用户的全部插件覆盖项并缓存；无覆盖时共享静态空映射，零额外分配。
    pub async fn plugin_overrides_for_target(
        &self,
        target: OverrideTarget,
    ) -> Result<Arc<TargetOverridesMap>> {
        if let Some(cached) = self.plugin_control_plane.get_overrides(target) {
            return Ok(cached);
        }
        let epoch_before = self
            .plugin_control_plane
            .override_epoch
            .load(Ordering::Acquire);
        let map = self
            .timed("plugin_overrides_for_target", "nuono_plugin_overrides", async {
                let query = match target {
                    OverrideTarget::Group(id) => plugin_overrides::Entity::find()
                        .filter(plugin_overrides::Column::GroupId.eq(id)),
                    OverrideTarget::User(id) => plugin_overrides::Entity::find()
                        .filter(plugin_overrides::Column::UserId.eq(id)),
                };
                let rows = query.all(self.orm()).await?;
                if rows.is_empty() {
                    return Ok::<_, NuonoError>(Arc::clone(
                        &self.plugin_control_plane.empty_overrides,
                    ));
                }
                let mut result = HashMap::with_capacity(rows.len());
                for mut row in rows {
                    let plugin_id = row.plugin_id.clone();
                    if row.config_patch_json.contains("$secret") {
                        match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                            &row.config_patch_json,
                        ) {
                            Ok(mut values) => {
                                match crate::plugin_global_settings::hydrate_secrets(
                                    self.orm(),
                                    &plugin_id,
                                    &mut values,
                                )
                                .await
                                {
                                    Ok(()) => {
                                        row.config_patch_json =
                                            serde_json::Value::Object(values).to_string();
                                        result.insert(plugin_id, PluginOverrideRecord::Ready(row));
                                    }
                                    Err(error @ NuonoError::ConfigValidation(_)) => {
                                        result.insert(
                                            plugin_id,
                                            PluginOverrideRecord::Broken(error.to_string()),
                                        );
                                    }
                                    Err(error) => return Err(error),
                                }
                            }
                            Err(error) => {
                                result.insert(
                                    plugin_id,
                                    PluginOverrideRecord::Broken(error.to_string()),
                                );
                            }
                        }
                    } else {
                        result.insert(plugin_id, PluginOverrideRecord::Ready(row));
                    }
                }
                Ok(Arc::new(result))
            })
            .await?;

        self.plugin_control_plane.store_overrides_if_current(
            epoch_before,
            target,
            Arc::clone(&map),
        );
        Ok(map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nuono_app::configuration::{ConfigurationActor, ConfigurationMode, OverridePatch};

    #[tokio::test]
    async fn site_snapshot_and_sparse_overrides_cache_and_invalidate_on_writes() {
        let db = crate::test_support::test_db(2).await;
        let owner = db
            .create_user(crate::db::NewUser {
                username: "cp_owner".into(),
                email: None,
                password: "a-valid-password-123".into(),
                role: "owner".into(),
                status: "active".into(),
                email_verified: false,
            })
            .await
            .unwrap()
            .id;
        db.sync_plugin("cp_probe", "1.0.0", &serde_json::json!({}))
            .await
            .unwrap();
        let group = db
            .ensure_group(
                &crate::groups::GroupIdentity::onebot("5001"),
                "控制面测试群",
            )
            .await
            .unwrap();

        let snap1 = db.plugin_site_snapshot().await.unwrap();
        let snap2 = db.plugin_site_snapshot().await.unwrap();
        assert!(
            Arc::ptr_eq(&snap1, &snap2),
            "二次读取应命中缓存并复用同一快照"
        );
        assert!(!snap1.any_group_overrides_allowed);
        assert!(!snap1.any_restricted_group_scope);

        // 空目标覆盖共享静态空表，且写入策略后自动失效站点快照。
        let empty1 = db
            .plugin_overrides_for_target(OverrideTarget::Group(group.id))
            .await
            .unwrap();
        let empty2 = db
            .plugin_overrides_for_target(OverrideTarget::Group(group.id + 99))
            .await
            .unwrap();
        assert!(empty1.is_empty());
        assert!(Arc::ptr_eq(&empty1, &empty2));

        let policy = db.plugin_policy("cp_probe").await.unwrap();
        db.save_plugin_policy(
            owner,
            "cp_probe",
            crate::plugin_global_settings::PluginPolicyPatch {
                expected_revision: policy.revision,
                allow_group_overrides: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let snap3 = db.plugin_site_snapshot().await.unwrap();
        assert_ne!(snap3.version, snap1.version);
        assert!(snap3.any_group_overrides_allowed);
        assert_eq!(db.plugin_control_plane.overrides_len(), 0);

        // 写入群级覆盖仅失效该群目标，重新读取立即生效。
        let actor = ConfigurationActor {
            user_id: owner,
            mode: ConfigurationMode::Administrator,
        };
        db.save_plugin_override(
            &actor,
            "cp_probe",
            OverrideTarget::Group(group.id),
            OverridePatch {
                config_version: 1,
                set_enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let overrides = db
            .plugin_overrides_for_target(OverrideTarget::Group(group.id))
            .await
            .unwrap();
        match overrides.get("cp_probe") {
            Some(PluginOverrideRecord::Ready(row)) => assert_eq!(row.enabled, Some(false)),
            other => panic!("期望命中 Ready 覆盖记录，实际为 {other:?}"),
        }

        db.shutdown().await.unwrap();
    }
}

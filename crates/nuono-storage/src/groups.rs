//! 规范群组身份持久化（群组身份仅由平台、命名空间与原生群/频道 ID 唯一确定，与消息传输路由或系统账号归属无关）。
use crate::{
    Database,
    entity::groups,
    error::{NuonoError, Result},
};
use nuono_domain::ConversationRef;
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QueryOrder, Set, Statement,
    sea_query::OnConflict,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicU64, Ordering},
};

pub use crate::group_sync::GroupBotRow;
pub use groups::Model as Group;

/// 进程内群对象缓存上限（按最近使用淘汰）。
const GROUP_CACHE_CAPACITY: usize = 8_192;
/// 进程内「群-机器人存在关系」去重缓存总条目上限，超出时淘汰最旧一半。
const KNOWN_GROUP_BOTS_CAPACITY: usize = 16_384;

#[derive(Debug, Default)]
struct GroupLruInner {
    tick: u64,
    by_key: HashMap<GroupIdentity, (u64, Group)>,
    by_tick: BTreeMap<u64, GroupIdentity>,
}

#[derive(Debug)]
struct CachedGroupBot {
    platform: Box<str>,
    bot_id: Box<str>,
    seq: u64,
}

/// 与所有 `Database` 克隆共享的群对象与在群机器人存在关系缓存。
///
/// - `groups` 消除入站群消息对 `nuono_groups` 的重复查询；
/// - `group_bots` 以 `group_id -> Vec<CachedGroupBot>` 存储，热路径只拿共享读锁且零堆分配，
///   彻底消除每条群消息都触发 SQLite 全局写锁的 `INSERT INTO nuono_group_bots`。
#[derive(Debug)]
pub(crate) struct GroupCache {
    group_epoch: AtomicU64,
    groups: Mutex<GroupLruInner>,
    group_bot_epoch: AtomicU64,
    group_bot_seq: AtomicU64,
    group_bots: RwLock<HashMap<i64, Vec<CachedGroupBot>>>,
}

impl GroupCache {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            group_epoch: AtomicU64::new(1),
            groups: Mutex::new(GroupLruInner::default()),
            group_bot_epoch: AtomicU64::new(1),
            group_bot_seq: AtomicU64::new(1),
            group_bots: RwLock::new(HashMap::new()),
        })
    }

    pub(crate) fn group_epoch(&self) -> u64 {
        self.group_epoch.load(Ordering::Acquire)
    }

    pub(crate) fn group_bot_epoch(&self) -> u64 {
        self.group_bot_epoch.load(Ordering::Acquire)
    }

    pub(crate) fn get_group(&self, identity: &GroupIdentity) -> Option<Group> {
        let mut guard = self.groups.lock().unwrap_or_else(|e| e.into_inner());
        let (old_tick, value) = {
            let entry = guard.by_key.get(identity)?;
            (entry.0, entry.1.clone())
        };
        guard.tick = guard.tick.wrapping_add(1);
        let new_tick = guard.tick;
        guard.by_tick.remove(&old_tick);
        guard.by_tick.insert(new_tick, identity.clone());
        if let Some(entry) = guard.by_key.get_mut(identity) {
            entry.0 = new_tick;
        }
        Some(value)
    }

    pub(crate) fn put_group_if_current(
        &self,
        epoch_before: u64,
        identity: GroupIdentity,
        group: Group,
    ) {
        let mut guard = self.groups.lock().unwrap_or_else(|e| e.into_inner());
        if self.group_epoch.load(Ordering::Acquire) != epoch_before {
            return;
        }
        if let Some((old_tick, _)) = guard.by_key.remove(&identity) {
            guard.by_tick.remove(&old_tick);
        }
        while guard.by_key.len() >= GROUP_CACHE_CAPACITY {
            if let Some((_, oldest_key)) = guard.by_tick.pop_first() {
                guard.by_key.remove(&oldest_key);
            } else {
                break;
            }
        }
        guard.tick = guard.tick.wrapping_add(1);
        let tick = guard.tick;
        guard.by_key.insert(identity.clone(), (tick, group));
        guard.by_tick.insert(tick, identity);
    }

    pub(crate) fn invalidate_group_id(&self, group_id: i64) {
        self.group_epoch.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.groups.lock().unwrap_or_else(|e| e.into_inner());
        let victims: Vec<(GroupIdentity, u64)> = guard
            .by_key
            .iter()
            .filter(|(_, (_, group))| group.id == group_id)
            .map(|(k, (tick, _))| (k.clone(), *tick))
            .collect();
        for (key, tick) in victims {
            guard.by_key.remove(&key);
            guard.by_tick.remove(&tick);
        }
    }

    pub(crate) fn invalidate_group_and_bots(&self, group_id: i64) {
        self.invalidate_group_id(group_id);
        self.group_bot_epoch.fetch_add(1, Ordering::AcqRel);
        self.group_bots
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&group_id);
    }

    pub(crate) fn invalidate_all(&self) {
        self.group_epoch.fetch_add(1, Ordering::AcqRel);
        self.group_bot_epoch.fetch_add(1, Ordering::AcqRel);
        let mut groups = self.groups.lock().unwrap_or_else(|e| e.into_inner());
        groups.by_key.clear();
        groups.by_tick.clear();
        drop(groups);
        self.group_bots
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(crate) fn has_group_bot(&self, group_id: i64, platform: &str, bot_id: &str) -> bool {
        let guard = self.group_bots.read().unwrap_or_else(|e| e.into_inner());
        guard.get(&group_id).is_some_and(|entries| {
            entries
                .iter()
                .any(|item| item.platform.as_ref() == platform && item.bot_id.as_ref() == bot_id)
        })
    }

    pub(crate) fn record_group_bot_if_current(
        &self,
        epoch_before: u64,
        group_id: i64,
        platform: &str,
        bot_id: &str,
    ) {
        let mut guard = self.group_bots.write().unwrap_or_else(|e| e.into_inner());
        if self.group_bot_epoch.load(Ordering::Acquire) != epoch_before {
            return;
        }
        let entries = guard.entry(group_id).or_default();
        if entries
            .iter()
            .any(|item| item.platform.as_ref() == platform && item.bot_id.as_ref() == bot_id)
        {
            return;
        }
        let seq = self.group_bot_seq.fetch_add(1, Ordering::Relaxed);
        entries.push(CachedGroupBot {
            platform: Box::from(platform),
            bot_id: Box::from(bot_id),
            seq,
        });

        let total: usize = guard.values().map(Vec::len).sum();
        if total > KNOWN_GROUP_BOTS_CAPACITY {
            let mut seqs: Vec<u64> = guard
                .values()
                .flat_map(|list| list.iter().map(|item| item.seq))
                .collect();
            let mid = seqs.len() / 2;
            let (_, threshold, _) = seqs.select_nth_unstable(mid);
            let cutoff = *threshold;
            guard.retain(|_, list| {
                list.retain(|item| item.seq > cutoff);
                !list.is_empty()
            });
        }
    }

    pub(crate) fn remove_group_bot(&self, group_id: i64, platform: &str, bot_id: &str) {
        self.group_bot_epoch.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.group_bots.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entries) = guard.get_mut(&group_id) {
            entries.retain(|item| {
                !(item.platform.as_ref() == platform && item.bot_id.as_ref() == bot_id)
            });
            if entries.is_empty() {
                guard.remove(&group_id);
            }
        }
    }

    pub(crate) fn invalidate_bot_groups(&self, platform: &str, bot_id: &str) {
        self.group_bot_epoch.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.group_bots.write().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entries| {
            entries.retain(|item| {
                !(item.platform.as_ref() == platform && item.bot_id.as_ref() == bot_id)
            });
            !entries.is_empty()
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct GroupIdentity {
    pub platform: String,
    pub namespace: String,
    pub conversation_kind: String,
    pub native_parent_id: String,
    pub native_group_id: String,
}

impl GroupIdentity {
    pub fn native_group(platform: &str, native: &str) -> Self {
        Self {
            platform: platform.into(),
            namespace: String::new(),
            conversation_kind: "group:native".into(),
            native_parent_id: String::new(),
            native_group_id: native.into(),
        }
    }

    pub fn onebot(native: &str) -> Self {
        Self::native_group("onebot", native)
    }

    pub fn from_conversation(conversation: &ConversationRef) -> Result<Option<Self>> {
        conversation
            .validate()
            .map_err(|error| NuonoError::Validation(error.to_string()))?;
        let (kind, identity, parent) = match conversation {
            ConversationRef::Direct { .. } => return Ok(None),
            ConversationRef::Group { group } => ("group", group, None),
            ConversationRef::Channel { channel, parent } => ("channel", channel, parent.as_ref()),
            _ => return Ok(None),
        };
        let scheme = serde_json::to_value(identity.scheme())?;
        let scheme = scheme
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("json:{}", scheme));
        // conversation_kind 包含平台适配器的 ID 编码方案（scheme），确保不同的 OpenID 空间与原生账号 ID 空间绝不会冲突；
        // native_parent_id 序列化时包含父级完整身份标识与显式格式版本号。
        Ok(Some(Self {
            platform: identity.platform().as_str().to_owned(),
            namespace: identity
                .namespace()
                .as_ref()
                .map(|id| id.as_str())
                .unwrap_or("")
                .to_owned(),
            conversation_kind: format!("{kind}:{scheme}"),
            native_parent_id: parent
                .map(|id| serde_json::to_string(&serde_json::json!([1, id])))
                .transpose()?
                .unwrap_or_default(),
            native_group_id: identity.value().as_str().to_owned(),
        }))
    }

    fn query(&self) -> sea_orm::Select<groups::Entity> {
        groups::Entity::find()
            .filter(groups::Column::Platform.eq(&self.platform))
            .filter(groups::Column::Namespace.eq(&self.namespace))
            .filter(groups::Column::ConversationKind.eq(&self.conversation_kind))
            .filter(groups::Column::NativeParentId.eq(&self.native_parent_id))
            .filter(groups::Column::NativeGroupId.eq(&self.native_group_id))
    }
}

/// 会话入站准入评估结果，用于区分管理员手动禁用与部署级服务准入策略拒绝。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationAccess {
    /// 允许正常进入事件管线（私聊 `group_id` 为 `None`，群聊附带已解析的规范群 ID 供后续复用）。
    Allowed { group_id: Option<i64> },
    /// 群已被管理员手动关闭，必须彻底静默阻断。
    Disabled,
    /// 群本身已开启，但被部署级服务权益策略拒绝（附带完整判定结果）。
    EntitlementDenied {
        group_id: i64,
        decision: nuono_app::entitlement::EntitlementDecision,
    },
}

/// 群显示名称允许保留的最大字符数（与手动改名校验上限保持一致）。
pub const MAX_GROUP_DISPLAY_NAME_CHARS: usize = 120;

/// 剔除群名中的 NUL 字节与其他不可见控制字符，并合并多余空白。
///
/// QQ 炫彩或特殊编码群名常夹带 `\0` 与 C0/C1 控制字节，SQLite `CHECK (instr(..., char(0)) = 0)`
/// 与 PostgreSQL UTF-8 均会拒绝写入，必须在落库前统一清洗。
pub(crate) fn strip_group_name_controls(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(256));
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch == '\0' {
            continue;
        }
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

/// 清洗平台同步或入站消息携带的群名：去除 `\0` 与控制字符、规整空白并裁剪到安全长度上限。
pub fn sanitize_group_display_name(raw: &str) -> String {
    strip_group_name_controls(raw)
        .chars()
        .take(MAX_GROUP_DISPLAY_NAME_CHARS)
        .collect()
}

/// 新发现群组的默认启用状态配置键（存储在 `nuono_global_configs`，缺省为 `true`）。
const NEW_GROUP_DEFAULT_ENABLED_KEY: &str = "groups.default_enabled";

impl Database {
    /// 读取新发现群组（同步拉取或首次收到消息）的默认群内功能开关状态，默认开启。
    pub async fn new_group_default_enabled(&self) -> Result<bool> {
        Ok(self
            .get_global_config(NEW_GROUP_DEFAULT_ENABLED_KEY)
            .await?
            .and_then(|value| value.as_bool())
            .unwrap_or(true))
    }

    /// 设置新发现群组的默认群内功能开关状态（仅影响后续新增群组，不改动已有群组）。
    pub async fn set_new_group_default_enabled(&self, enabled: bool) -> Result<()> {
        self.set_global_config(
            NEW_GROUP_DEFAULT_ENABLED_KEY,
            serde_json::Value::Bool(enabled),
        )
        .await
    }

    pub async fn group_for_identity(&self, identity: &GroupIdentity) -> Result<Option<Group>> {
        Ok(identity.query().one(self.orm()).await?)
    }

    pub async fn group_for_onebot(&self, native: &str) -> Result<Option<Group>> {
        self.group_for_identity(&GroupIdentity::onebot(native))
            .await
    }
    pub async fn is_conversation_enabled(&self, conversation: &ConversationRef) -> Result<bool> {
        self.is_conversation_enabled_with_context(conversation, "", None)
            .await
    }

    /// 主动失效全部群对象与在群机器人缓存。
    pub fn invalidate_group_cache(&self) {
        self.group_cache.invalidate_all();
        self.bump_history_lookup_epoch();
    }

    pub(crate) fn invalidate_group_cache_for_id(&self, group_id: i64) {
        self.group_cache.invalidate_group_id(group_id);
        self.bump_history_lookup_epoch();
    }

    /// 检查会话是否启用，并在群组首次建档或当前名称为空时顺手回填群名与在群机器人归属。
    pub async fn is_conversation_enabled_with_context(
        &self,
        conversation: &ConversationRef,
        display_name: &str,
        bot: Option<(&str, &str)>,
    ) -> Result<bool> {
        Ok(matches!(
            self.conversation_access_with_context(conversation, display_name, bot)
                .await?,
            ConversationAccess::Allowed { .. }
        ))
    }

    /// 评估会话的完整入站准入状态：区分私聊放行、管理员手动关群与部署级服务策略拒绝。
    pub async fn conversation_access_with_context(
        &self,
        conversation: &ConversationRef,
        display_name: &str,
        bot: Option<(&str, &str)>,
    ) -> Result<ConversationAccess> {
        let Some(identity) = GroupIdentity::from_conversation(conversation)? else {
            return Ok(ConversationAccess::Allowed { group_id: None });
        };
        let group = self.ensure_group(&identity, display_name).await?;
        if let Some((platform, bot_id)) = bot {
            self.record_group_bot(group.id, platform, bot_id).await?;
        }
        if !group.enabled {
            return Ok(ConversationAccess::Disabled);
        }
        if !nuono_app::entitlement::has_entitlement_provider() {
            return Ok(ConversationAccess::Allowed {
                group_id: Some(group.id),
            });
        }
        let query = nuono_app::entitlement::GroupEntitlementQuery::for_group(group.id);
        let decision = nuono_app::entitlement::check_group_entitlement(&query).await;
        if decision.is_allowed() {
            Ok(ConversationAccess::Allowed {
                group_id: Some(group.id),
            })
        } else {
            Ok(ConversationAccess::EntitlementDenied {
                group_id: group.id,
                decision,
            })
        }
    }

    pub async fn group_by_id(&self, group_id: i64) -> Result<Option<Group>> {
        Ok(groups::Entity::find_by_id(group_id).one(self.orm()).await?)
    }

    pub async fn group_for_conversation(
        &self,
        conversation: &ConversationRef,
    ) -> Result<Option<Group>> {
        match GroupIdentity::from_conversation(conversation)? {
            Some(identity) => Ok(identity.query().one(self.orm()).await?),
            None => Ok(None),
        }
    }

    /// 在单个写事务内移除群组记录及其附属配置（保留历史会话与审计轨迹，仅解除外键关联）。
    pub async fn delete_group(&self, group_id: i64) -> Result<Group> {
        let tx = self.begin_write().await?;
        let Some(group) = groups::Entity::find_by_id(group_id).one(&tx).await? else {
            return Err(NuonoError::NotFound("群不存在".into()));
        };
        let backend = self.backend();
        // 保留操作审计轨迹，仅解除指向被删群的外键引用。
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            "UPDATE nuono_audit_events SET group_id = NULL WHERE group_id = $1",
            [group_id.into()],
        ))
        .await?;
        // 清理该群的插件覆盖、准入范围名单、管理授权与周期配额权益。
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM nuono_plugin_overrides WHERE group_id = $1",
            [group_id.into()],
        ))
        .await?;
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM nuono_plugin_scope_targets WHERE group_id = $1",
            [group_id.into()],
        ))
        .await?;
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM nuono_plugin_subscriptions WHERE group_id = $1",
            [group_id.into()],
        ))
        .await?;
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM nuono_group_authorizations WHERE group_id = $1",
            [group_id.into()],
        ))
        .await?;
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM nuono_entitlements WHERE subject_type = 'group' AND subject_id = $1",
            [group_id.into()],
        ))
        .await?;
        // 清理按平台 + 原生群号绑定的群专属 AI 角色（仅在 AI 扩展表已初始化时执行，兼容纯核心库）。
        let has_persona_bindings = match backend {
            sea_orm::DatabaseBackend::Sqlite => tx
                .query_one_raw(Statement::from_string(
                    backend,
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='nuono_ai_persona_bindings'",
                ))
                .await?
                .is_some(),
            _ => tx
                .query_one_raw(Statement::from_string(
                    backend,
                    "SELECT 1 FROM information_schema.tables WHERE table_schema='public' AND table_name='nuono_ai_persona_bindings'",
                ))
                .await?
                .is_some(),
        };
        if has_persona_bindings {
            tx.execute_raw(Statement::from_sql_and_values(
                backend,
                "DELETE FROM nuono_ai_persona_bindings \
                 WHERE platform = $1 AND group_id = $2 AND COALESCE(namespace, '') = $3",
                [
                    group.platform.clone().into(),
                    group.native_group_id.clone().into(),
                    group.namespace.clone().into(),
                ],
            ))
            .await?;
        }
        // 删除群主记录：nuono_group_bots 通过外键级联清理，nuono_conversations.group_id 自动置空。
        tx.execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM nuono_groups WHERE id = $1",
            [group_id.into()],
        ))
        .await?;
        tx.commit().await?;
        self.group_cache.invalidate_group_and_bots(group_id);
        self.invalidate_plugin_control_plane();
        Ok(group)
    }

    pub async fn ensure_group(
        &self,
        identity: &GroupIdentity,
        display_name: &str,
    ) -> Result<Group> {
        if [
            &identity.platform,
            &identity.namespace,
            &identity.conversation_kind,
            &identity.native_parent_id,
            &identity.native_group_id,
        ]
        .iter()
        .map(|value| value.len())
        .sum::<usize>()
            > 1024
        {
            return Err(NuonoError::Validation("完整群身份超过1024字节".into()));
        }
        if identity.platform.is_empty()
            || identity.conversation_kind.is_empty()
            || identity.native_group_id.is_empty()
        {
            return Err(NuonoError::Validation("群身份不完整".into()));
        }
        let clean_name = sanitize_group_display_name(display_name);
        if let Some(cached) = self.group_cache.get_group(identity)
            && (!cached.display_name.trim().is_empty() || clean_name.is_empty())
        {
            return Ok(cached);
        }
        let epoch_before = self.group_cache.group_epoch();
        if let Some(existing) = identity.query().one(self.orm()).await? {
            if existing.display_name.trim().is_empty() && !clean_name.is_empty() {
                let now = chrono::Utc::now().timestamp_millis();
                self.orm()
                    .execute_raw(Statement::from_sql_and_values(
                        self.backend(),
                        "UPDATE nuono_groups SET display_name=$1,updated_at_ms=$2,revision=revision+1 WHERE id=$3 AND TRIM(display_name)=''",
                        [clean_name.into(), now.into(), existing.id.into()],
                    ))
                    .await?;
                self.group_cache.invalidate_group_id(existing.id);
                if let Some(updated) = self.group_by_id(existing.id).await? {
                    return Ok(updated);
                }
            }
            self.group_cache
                .put_group_if_current(epoch_before, identity.clone(), existing.clone());
            return Ok(existing);
        }
        let default_enabled = self.new_group_default_enabled().await?;
        let now = chrono::Utc::now().timestamp_millis();
        groups::Entity::insert(groups::ActiveModel {
            platform: Set(identity.platform.clone()),
            namespace: Set(identity.namespace.clone()),
            conversation_kind: Set(identity.conversation_kind.clone()),
            native_parent_id: Set(identity.native_parent_id.clone()),
            native_group_id: Set(identity.native_group_id.clone()),
            display_name: Set(clean_name),
            enabled: Set(default_enabled),
            revision: Set(1),
            created_at_ms: Set(now),
            updated_at_ms: Set(now),
            ..Default::default()
        })
        .on_conflict(
            OnConflict::columns([
                groups::Column::Platform,
                groups::Column::Namespace,
                groups::Column::ConversationKind,
                groups::Column::NativeParentId,
                groups::Column::NativeGroupId,
            ])
            .do_nothing()
            .to_owned(),
        )
        .exec_without_returning(self.orm())
        .await?;
        let epoch_after_insert = self.group_cache.group_epoch();
        let group = identity
            .query()
            .one(self.orm())
            .await?
            .ok_or_else(|| NuonoError::NotFound("群对象初始化失败".into()))?;
        self.group_cache
            .put_group_if_current(epoch_after_insert, identity.clone(), group.clone());
        Ok(group)
    }

    pub async fn all_groups(&self) -> Result<Vec<Group>> {
        Ok(groups::Entity::find()
            .order_by_asc(groups::Column::Id)
            .all(self.orm())
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn complete_group_identity_is_unique_without_bot_or_owner_identity() {
        let db = crate::test_support::test_db(4).await;
        let base = GroupIdentity {
            platform: "qq".into(),
            namespace: "".into(),
            conversation_kind: "group:numeric".into(),
            native_parent_id: "".into(),
            native_group_id: "00123".into(),
        };
        let (a, b) = tokio::join!(db.ensure_group(&base, "A"), db.ensure_group(&base, "B"));
        let a = a.unwrap();
        assert_eq!(a.id, b.unwrap().id);
        for alternative in [
            GroupIdentity {
                platform: "wechat".into(),
                ..base.clone()
            },
            GroupIdentity {
                namespace: "tenant".into(),
                ..base.clone()
            },
            GroupIdentity {
                native_parent_id: "space".into(),
                ..base.clone()
            },
            GroupIdentity {
                conversation_kind: "channel:numeric".into(),
                ..base.clone()
            },
            GroupIdentity {
                native_group_id: "123".into(),
                ..base.clone()
            },
        ] {
            assert_ne!(a.id, db.ensure_group(&alternative, "").await.unwrap().id);
        }
        db.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn sync_preserves_shared_object_switch_and_does_not_create_authority() {
        let db = crate::test_support::test_db(2).await;
        let (first_id, created) = db
            .upsert_synced_group(&serde_json::json!({"group_id":123,"group_name":"First"}))
            .await
            .unwrap();
        assert!(created);
        let group = db.group_for_onebot("123").await.unwrap().unwrap();
        assert_eq!(first_id, group.id);
        let conversation = ConversationRef::group(
            nuono_domain::IdentityRef::new(
                nuono_domain::Platform::OneBot,
                nuono_domain::IdentityKind::Group,
                nuono_domain::IdentityScheme::Native,
                "123",
                None::<String>,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            GroupIdentity::from_conversation(&conversation).unwrap(),
            Some(GroupIdentity::onebot("123"))
        );
        assert_eq!(
            db.group_for_conversation(&conversation)
                .await
                .unwrap()
                .unwrap()
                .id,
            group.id
        );
        nuono_app::groups::GroupStore::toggle_group(&db, group.id, false)
            .await
            .unwrap();
        let (second_id, created_again) = db
            .upsert_synced_group(&serde_json::json!({"group_id":123,"group_name":"Renamed"}))
            .await
            .unwrap();
        assert_eq!(second_id, group.id);
        assert!(!created_again);
        let refreshed = db.group_by_id(group.id).await.unwrap().unwrap();
        assert_eq!(refreshed.display_name, "Renamed");
        assert!(!refreshed.enabled);
        assert!(!db.is_group_enabled("123").await.unwrap());
        assert!(!db.is_conversation_enabled(&conversation).await.unwrap());
        assert!(
            db.group_configuration_grants(group.id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            db.upsert_synced_group(&serde_json::json!({"group_id":"00123"}))
                .await
                .is_err()
        );
        // 覆盖同步应补齐新群并清理已退群，但不影响其他机器人的存在记录。
        let other = db
            .ensure_group(&GroupIdentity::onebot("456"), "Second")
            .await
            .unwrap();
        db.replace_bot_groups("onebot", "10001", &[group.id, other.id])
            .await
            .unwrap();
        db.record_group_bot(group.id, "onebot", "10002")
            .await
            .unwrap();
        db.replace_bot_groups("onebot", "10001", &[other.id])
            .await
            .unwrap();
        let map = db.list_group_bots(&[group.id, other.id]).await.unwrap();
        assert_eq!(
            map.get(&group.id)
                .unwrap()
                .iter()
                .map(|r| r.bot_id.as_str())
                .collect::<Vec<_>>(),
            vec!["10002"]
        );
        assert_eq!(
            map.get(&other.id)
                .unwrap()
                .iter()
                .map(|r| r.bot_id.as_str())
                .collect::<Vec<_>>(),
            vec!["10001"]
        );
        // 切换为新群默认关闭后，后续同步或首次发言建档的新群默认处于关闭状态，不影响已有群组。
        assert!(db.new_group_default_enabled().await.unwrap());
        db.set_new_group_default_enabled(false).await.unwrap();
        assert!(!db.new_group_default_enabled().await.unwrap());
        assert!(db.is_group_enabled("456").await.unwrap());
        let (synced_id, created) = db
            .upsert_synced_group(&serde_json::json!({"group_id":789,"group_name":"NewSynced"}))
            .await
            .unwrap();
        assert!(created);
        assert!(!db.group_by_id(synced_id).await.unwrap().unwrap().enabled);
        let msg_group = db
            .ensure_group(&GroupIdentity::onebot("790"), "FromMsg")
            .await
            .unwrap();
        assert!(!msg_group.enabled);
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn special_control_and_nul_group_names_never_block_access_or_sync() {
        let db = crate::test_support::test_db(4).await;
        let raw_name = "异鸣环潮\u{0000}\u{0001}\u{0014} ǿ\u{0000}C<$ÿĀ\u{0000}\u{0000}><$ÿĀ\u{0000}\u{0000}> ǿ C";
        let expected = "异鸣环潮 ǿC<$ÿĀ><$ÿĀ> ǿ C";

        // 模拟历史上先建档了空名群，随后收到带 NUL/控制字符群名的消息时能够正常回填并放行。
        let existing = db
            .ensure_group(&GroupIdentity::onebot("1053444860"), "")
            .await
            .unwrap();
        assert_eq!(existing.display_name, "");

        let conversation = ConversationRef::group(
            nuono_domain::IdentityRef::new(
                nuono_domain::Platform::OneBot,
                nuono_domain::IdentityKind::Group,
                nuono_domain::IdentityScheme::Native,
                "1053444860",
                None::<String>,
            )
            .unwrap(),
        )
        .unwrap();
        let access = db
            .conversation_access_with_context(
                &conversation,
                raw_name,
                Some(("onebot", "3836412345")),
            )
            .await
            .unwrap();
        assert_eq!(
            access,
            ConversationAccess::Allowed {
                group_id: Some(existing.id)
            }
        );

        let updated = db.group_for_onebot("1053444860").await.unwrap().unwrap();
        assert_eq!(updated.display_name, expected);

        // 群列表同步遇到含 NUL 的新群名与纯控制字符群名时均不得失败。
        let (synced_id, created) = db
            .upsert_synced_group(&serde_json::json!({
                "group_id": 1053444861,
                "group_name": raw_name
            }))
            .await
            .unwrap();
        assert!(created);
        assert_eq!(
            db.group_by_id(synced_id)
                .await
                .unwrap()
                .unwrap()
                .display_name,
            expected
        );

        let (empty_ctrl_id, _) = db
            .upsert_synced_group(&serde_json::json!({
                "group_id": 1053444862,
                "group_name": "\u{0000}\u{0014}  "
            }))
            .await
            .unwrap();
        assert_eq!(
            db.group_by_id(empty_ctrl_id)
                .await
                .unwrap()
                .unwrap()
                .display_name,
            ""
        );

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn delete_group_cleans_associated_records_and_preserves_audit_trail() {
        let db = crate::test_support::test_db(2).await;
        let group = db
            .ensure_group(&GroupIdentity::onebot("1060600128"), "阴阳师萌新交流群")
            .await
            .unwrap();
        db.record_group_bot(group.id, "onebot", "3297047183")
            .await
            .unwrap();

        // 模拟退群自动摘除机器人归属。
        assert!(
            db.remove_group_bot(group.id, "onebot", "3297047183")
                .await
                .unwrap()
        );
        assert!(
            !db.list_group_bots(&[group.id])
                .await
                .unwrap()
                .contains_key(&group.id)
        );

        // 写入关联的审计记录、权益与群内机器人后再删除群记录，必须事务完整清理且不丢审计。
        db.record_group_bot(group.id, "onebot", "3297047183")
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        db.orm()
            .execute_raw(Statement::from_sql_and_values(
                db.backend(),
                "INSERT INTO nuono_audit_events (category, occurred_at_ms, action, result, group_id, details_json) \
                 VALUES ('audit', $1, 'group.toggle', 'ok', $2, '{}')",
                [now.into(), group.id.into()],
            ))
            .await
            .unwrap();
        db.orm()
            .execute_raw(Statement::from_sql_and_values(
                db.backend(),
                "INSERT INTO nuono_entitlements (subject_type, subject_id, feature_key, source, status, starts_at_ms, limits_json, updated_at_ms) \
                 VALUES ('group', $1, 'ai.token_quota', 'manual', 'active', $2, '{}', $2)",
                [group.id.into(), now.into()],
            ))
            .await
            .unwrap();

        let deleted = db.delete_group(group.id).await.unwrap();
        assert_eq!(deleted.native_group_id, "1060600128");
        assert!(db.group_by_id(group.id).await.unwrap().is_none());
        assert!(db.list_group_bots(&[group.id]).await.unwrap().is_empty());

        // 审计记录仍保留，但 group_id 已置空；再次删同一群返回 NotFound。
        let audit_rows = db
            .orm()
            .query_all_raw(Statement::from_string(
                db.backend(),
                "SELECT group_id FROM nuono_audit_events WHERE action = 'group.toggle'",
            ))
            .await
            .unwrap();
        assert_eq!(audit_rows.len(), 1);
        assert_eq!(
            audit_rows[0]
                .try_get::<Option<i64>>("", "group_id")
                .unwrap(),
            None
        );
        assert!(matches!(
            db.delete_group(group.id).await,
            Err(NuonoError::NotFound(_))
        ));

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn sync_persists_member_counts_and_exposes_them_in_group_list() {
        let db = crate::test_support::test_db(2).await;
        let (gid, created) = db
            .upsert_synced_group(&serde_json::json!({
                "group_id": 10086,
                "group_name": "测试群",
                "member_count": 42,
                "max_member_count": 500
            }))
            .await
            .unwrap();
        assert!(created);

        let rows = nuono_app::groups::GroupStore::list_groups(&db, None)
            .await
            .unwrap();
        let row = rows
            .iter()
            .find(|item| item.group_id == gid.to_string())
            .unwrap();
        assert_eq!(row.member_count, Some(42));
        assert_eq!(row.max_member_count, Some(500));

        // 仅更新人数且不传新群名时，保留原群名并刷新人数。
        assert!(
            db.sync_group_metadata(gid, None, Some(58), None)
                .await
                .unwrap()
        );
        // 数值完全不变时返回 false，避免多余写盘。
        assert!(
            !db.sync_group_metadata(gid, Some("测试群"), Some(58), Some(500))
                .await
                .unwrap()
        );
        let refreshed = db.group_by_id(gid).await.unwrap().unwrap();
        assert_eq!(refreshed.display_name, "测试群");
        assert_eq!(refreshed.member_count, Some(58));
        assert_eq!(refreshed.max_member_count, Some(500));

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn group_and_bot_caches_skip_redundant_writes_and_invalidate_on_mutations() {
        let db = crate::test_support::test_db(2).await;
        let identity = GroupIdentity::onebot("88001");
        let group = db.ensure_group(&identity, "缓存群").await.unwrap();
        assert!(group.enabled);

        // 首次登记在群机器人写入库并写入去重缓存；移除后应清除缓存并允许再次落库。
        db.record_group_bot(group.id, "onebot", "bot-1")
            .await
            .unwrap();
        assert!(db.group_cache.has_group_bot(group.id, "onebot", "bot-1"));
        assert!(
            db.remove_group_bot(group.id, "onebot", "bot-1")
                .await
                .unwrap()
        );
        assert!(!db.group_cache.has_group_bot(group.id, "onebot", "bot-1"));
        db.record_group_bot(group.id, "onebot", "bot-1")
            .await
            .unwrap();
        assert_eq!(
            db.list_group_bots(&[group.id])
                .await
                .unwrap()
                .get(&group.id)
                .map(Vec::len),
            Some(1)
        );

        // 覆盖同步踢出旧群时，同步清除对应机器人的在群缓存。
        db.replace_bot_groups("onebot", "bot-1", &[]).await.unwrap();
        assert!(!db.group_cache.has_group_bot(group.id, "onebot", "bot-1"));

        // 切换群开关与改名均实时失效群缓存。
        nuono_app::groups::GroupStore::toggle_group(&db, group.id, false)
            .await
            .unwrap();
        let toggled = db.ensure_group(&identity, "").await.unwrap();
        assert!(!toggled.enabled);

        nuono_app::groups::GroupStore::rename_group(&db, group.id, "已改名")
            .await
            .unwrap();
        let renamed = db.ensure_group(&identity, "").await.unwrap();
        assert_eq!(renamed.display_name, "已改名");

        db.shutdown().await.unwrap();
    }
}

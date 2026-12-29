//! 群组同步与群内机器人归属持久化（只维护群显示资料和机器人存在关系，不授予账号权限）。
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::{
    Database,
    error::{NuonoError, Result},
    groups::{GroupIdentity, sanitize_group_display_name},
};
use sea_orm::{ConnectionTrait, Statement};

/// 群组内已记录的机器人条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupBotRow {
    pub group_id: i64,
    pub platform: String,
    pub bot_id: String,
    pub synced_at_ms: i64,
}

fn optional_member_count(value: &serde_json::Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        value.get(*key).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        })
    })
}

impl Database {
    /// 同步一条 OneBot 群记录，返回内部群对象 ID 以及是否为新建记录。
    pub async fn upsert_synced_group(&self, g: &serde_json::Value) -> Result<(i64, bool)> {
        self.upsert_synced_group_for_platform("onebot", g).await
    }

    /// 同步一条数字群号平台（OneBot / Milky）的群记录，返回内部群对象 ID 以及是否为新建记录。
    pub async fn upsert_synced_group_for_platform(
        &self,
        platform: &str,
        g: &serde_json::Value,
    ) -> Result<(i64, bool)> {
        let platform = platform.trim();
        if platform.is_empty() {
            return Err(NuonoError::InvalidInput("群同步平台标识不能为空".into()));
        }
        let native = g
            .get("group_id")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .ok_or_else(|| NuonoError::InvalidInput("平台返回的群号无效".into()))?;
        let number = native
            .parse::<i64>()
            .ok()
            .filter(|n| *n > 0 && n.to_string() == native)
            .ok_or_else(|| NuonoError::InvalidInput("群号必须为规范正整数".into()))?;
        let identity = GroupIdentity::native_group(platform, &number.to_string());
        let existed = self.group_for_identity(&identity).await?.is_some();
        let name = g
            .get("group_name")
            .or_else(|| g.get("name"))
            .and_then(|v| v.as_str())
            .map(sanitize_group_display_name)
            .unwrap_or_default();
        let member_count = optional_member_count(g, &["member_count", "group_member_num"]);
        let max_member_count = optional_member_count(g, &["max_member_count"]);
        let group = self.ensure_group(&identity, &name).await?;
        // 平台返回非空群名或群人数时才回写，避免协议端偶发缺省值把已有资料冲掉。
        self.sync_group_metadata(
            group.id,
            (!name.is_empty()).then_some(name.as_str()),
            member_count,
            max_member_count,
        )
        .await?;
        Ok((group.id, !existed))
    }

    /// 按平台与可选命名空间查询已记录的原生群组（供 QQ 官方等不支持全量群列表的平台逐群同步信息）。
    pub async fn list_groups_for_platform(
        &self,
        platform: &str,
        namespace: Option<&str>,
    ) -> Result<Vec<crate::entity::groups::Model>> {
        use crate::entity::groups;
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};

        let mut query = groups::Entity::find().filter(groups::Column::Platform.eq(platform));
        if let Some(ns) = namespace.map(str::trim).filter(|value| !value.is_empty()) {
            query = query.filter(groups::Column::Namespace.eq(ns));
        }
        Ok(query
            .order_by_asc(groups::Column::Id)
            .all(self.orm())
            .await?)
    }

    /// 将平台返回的非空群名称与人数信息回写到群记录；返回 `true` 表示实际更新了字段。
    pub async fn sync_group_metadata(
        &self,
        group_id: i64,
        display_name: Option<&str>,
        member_count: Option<u64>,
        max_member_count: Option<u64>,
    ) -> Result<bool> {
        let Some(existing) = self.group_by_id(group_id).await? else {
            return Err(NuonoError::NotFound("群不存在".into()));
        };
        let next_name = display_name
            .map(sanitize_group_display_name)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| existing.display_name.clone());
        let next_member_count = member_count
            .and_then(|count| i64::try_from(count).ok())
            .or(existing.member_count);
        let next_max_member_count = max_member_count
            .and_then(|count| i64::try_from(count).ok())
            .or(existing.max_member_count);
        if next_name == existing.display_name
            && next_member_count == existing.member_count
            && next_max_member_count == existing.max_member_count
        {
            return Ok(false);
        }
        self.orm()
            .execute_raw(Statement::from_sql_and_values(
                self.backend(),
                "UPDATE nuono_groups \
                 SET display_name=$1, member_count=$2, max_member_count=$3, updated_at_ms=$4, revision=revision+1 \
                 WHERE id=$5",
                [
                    next_name.into(),
                    next_member_count.into(),
                    next_max_member_count.into(),
                    chrono::Utc::now().timestamp_millis().into(),
                    group_id.into(),
                ],
            ))
            .await?;
        self.invalidate_group_cache_for_id(group_id);
        Ok(true)
    }

    /// 幂等记录某机器人存在于指定群中（供入站群事件热路径使用，命中进程内去重缓存时零写库、零写锁）。
    pub async fn record_group_bot(
        &self,
        group_id: i64,
        platform: &str,
        bot_id: &str,
    ) -> Result<()> {
        let platform = platform.trim();
        let bot_id = bot_id.trim();
        if platform.is_empty() || bot_id.is_empty() {
            return Ok(());
        }
        if self.group_cache.has_group_bot(group_id, platform, bot_id) {
            return Ok(());
        }
        let epoch_before = self.group_cache.group_bot_epoch();
        let now = chrono::Utc::now().timestamp_millis();
        self.orm()
            .execute_raw(Statement::from_sql_and_values(
                self.backend(),
                "INSERT INTO nuono_group_bots (group_id, platform, bot_id, synced_at_ms) \
                 VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (group_id, platform, bot_id) DO NOTHING",
                [group_id.into(), platform.into(), bot_id.into(), now.into()],
            ))
            .await?;
        self.group_cache
            .record_group_bot_if_current(epoch_before, group_id, platform, bot_id);
        Ok(())
    }

    /// 机器人退群或被踢出群时，移除该机器人在指定群内的存在记录；返回 `true` 表示确实移除了记录。
    pub async fn remove_group_bot(
        &self,
        group_id: i64,
        platform: &str,
        bot_id: &str,
    ) -> Result<bool> {
        let platform = platform.trim();
        let bot_id = bot_id.trim();
        if platform.is_empty() || bot_id.is_empty() {
            return Ok(false);
        }
        let result = self
            .orm()
            .execute_raw(Statement::from_sql_and_values(
                self.backend(),
                "DELETE FROM nuono_group_bots WHERE group_id=$1 AND platform=$2 AND bot_id=$3",
                [group_id.into(), platform.into(), bot_id.into()],
            ))
            .await?;
        self.group_cache
            .remove_group_bot(group_id, platform, bot_id);
        Ok(result.rows_affected() > 0)
    }

    /// 按会话定位已建档群组并移除指定机器人的在群记录（群不存在时静默忽略，不会新建群档）。
    pub async fn remove_group_bot_for_conversation(
        &self,
        conversation: &nuono_domain::ConversationRef,
        platform: &str,
        bot_id: &str,
    ) -> Result<bool> {
        let Some(group) = self.group_for_conversation(conversation).await? else {
            return Ok(false);
        };
        self.remove_group_bot(group.id, platform, bot_id).await
    }

    /// 按一次全量群列表同步结果覆盖某个机器人的在群集合（补齐新入群并清理已退群的关联）。
    pub async fn replace_bot_groups(
        &self,
        platform: &str,
        bot_id: &str,
        group_ids: &[i64],
    ) -> Result<()> {
        let platform = platform.trim();
        let bot_id = bot_id.trim();
        if platform.is_empty() || bot_id.is_empty() {
            return Ok(());
        }
        let now = chrono::Utc::now().timestamp_millis();
        let target: BTreeSet<i64> = group_ids.iter().copied().collect();
        let tx = self.begin_write().await?;
        let backend = self.backend();
        let existing_rows = tx
            .query_all_raw(Statement::from_sql_and_values(
                backend,
                "SELECT group_id FROM nuono_group_bots WHERE platform=$1 AND bot_id=$2",
                [platform.into(), bot_id.into()],
            ))
            .await?;
        let mut stale = Vec::new();
        for row in existing_rows {
            let group_id: i64 = row.try_get("", "group_id")?;
            if !target.contains(&group_id) {
                stale.push(group_id);
            }
        }
        for group_id in stale {
            tx.execute_raw(Statement::from_sql_and_values(
                backend,
                "DELETE FROM nuono_group_bots WHERE group_id=$1 AND platform=$2 AND bot_id=$3",
                [group_id.into(), platform.into(), bot_id.into()],
            ))
            .await?;
        }
        for group_id in target {
            tx.execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO nuono_group_bots (group_id, platform, bot_id, synced_at_ms) \
                 VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (group_id, platform, bot_id) \
                 DO UPDATE SET synced_at_ms = excluded.synced_at_ms",
                [group_id.into(), platform.into(), bot_id.into(), now.into()],
            ))
            .await?;
        }
        tx.commit().await?;
        self.group_cache.invalidate_bot_groups(platform, bot_id);
        Ok(())
    }

    /// 读取全部群组与机器人的存在关系。
    pub async fn all_group_bots(&self) -> Result<Vec<GroupBotRow>> {
        let rows = self
            .orm()
            .query_all_raw(Statement::from_string(
                self.backend(),
                "SELECT group_id, platform, bot_id, synced_at_ms \
                 FROM nuono_group_bots \
                 ORDER BY group_id, platform, bot_id",
            ))
            .await?;
        rows.into_iter()
            .map(|row| {
                Ok(GroupBotRow {
                    group_id: row.try_get("", "group_id")?,
                    platform: row.try_get("", "platform")?,
                    bot_id: row.try_get("", "bot_id")?,
                    synced_at_ms: row.try_get("", "synced_at_ms")?,
                })
            })
            .collect()
    }

    /// 按内部群 ID 批量汇总各群内的机器人记录。
    pub async fn list_group_bots(
        &self,
        group_ids: &[i64],
    ) -> Result<HashMap<i64, Vec<GroupBotRow>>> {
        if group_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let wanted: HashSet<i64> = group_ids.iter().copied().collect();
        let mut grouped: HashMap<i64, Vec<GroupBotRow>> = HashMap::new();
        for row in self.all_group_bots().await? {
            if wanted.contains(&row.group_id) {
                grouped.entry(row.group_id).or_default().push(row);
            }
        }
        Ok(grouped)
    }

    /// 查询指定账号已验证的平台身份（platform, namespace, native_user_id）。
    pub async fn verified_user_platform_identities(
        &self,
        user_id: i64,
    ) -> Result<Vec<(String, String, String)>> {
        let rows = self
            .orm()
            .query_all_raw(Statement::from_sql_and_values(
                self.backend(),
                "SELECT platform, namespace, native_user_id \
                 FROM nuono_platform_identities \
                 WHERE user_id=$1 AND verified_at_ms IS NOT NULL \
                 ORDER BY id",
                [user_id.into()],
            ))
            .await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get("", "platform")?,
                    row.try_get("", "namespace")?,
                    row.try_get("", "native_user_id")?,
                ))
            })
            .collect()
    }
}

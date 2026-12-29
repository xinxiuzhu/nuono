//! 进程内入站过滤规则与黑名单预编译快照缓存，写操作后主动失效。
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use nuono_app::filter::{CompiledFilterSnapshot, FilterRuleSpec, FilterStore};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use tokio::sync::RwLock;

use crate::{Database, entity::filter_rules, error::Result};

/// 与所有 `Database` 克隆共享的过滤规则快照缓存。
#[derive(Debug, Default)]
pub(crate) struct FilterCache {
    snapshot: RwLock<Option<Arc<CompiledFilterSnapshot>>>,
}

impl FilterCache {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) async fn get(&self) -> Option<Arc<CompiledFilterSnapshot>> {
        self.snapshot.read().await.clone()
    }

    pub(crate) async fn store(&self, snapshot: Arc<CompiledFilterSnapshot>) {
        *self.snapshot.write().await = Some(snapshot);
    }

    pub(crate) async fn invalidate(&self) {
        *self.snapshot.write().await = None;
    }
}

impl Database {
    /// 获取已编译的过滤规则与黑名单只读快照；命中缓存时零数据库查询。
    pub async fn filter_snapshot(&self) -> Result<Arc<CompiledFilterSnapshot>> {
        if let Some(cached) = self.filter_cache.get().await {
            return Ok(cached);
        }
        let snapshot = self
            .timed("filter_snapshot", "nuono_filter_rules", async {
                let rows = filter_rules::Entity::find()
                    .filter(filter_rules::Column::Enabled.eq(true))
                    .all(self.orm())
                    .await?;
                let mut user_blacklist = HashSet::new();
                let mut group_blacklist = HashSet::new();
                let mut other_blacklists = HashSet::new();
                let mut raw_rules_by_type: HashMap<String, Vec<FilterRuleSpec>> = HashMap::new();

                for row in rows {
                    if row.filter_type == crate::security::BLACKLIST_USER_TYPE {
                        if let Some(target_id) = row.target_id {
                            user_blacklist.insert(target_id);
                        }
                    } else if row.filter_type == crate::security::BLACKLIST_GROUP_TYPE {
                        if let Some(target_id) = row.target_id {
                            group_blacklist.insert(target_id);
                        }
                    } else if let Some(kind) = row.filter_type.strip_prefix("blacklist_") {
                        if let Some(target_id) = row.target_id {
                            other_blacklists.insert((kind.to_owned(), target_id));
                        }
                    } else {
                        raw_rules_by_type.entry(row.filter_type).or_default().push(
                            FilterRuleSpec {
                                pattern: row.pattern,
                                match_mode: row.match_mode,
                            },
                        );
                    }
                }
                Ok::<_, crate::error::NuonoError>(Arc::new(CompiledFilterSnapshot::build(
                    user_blacklist,
                    group_blacklist,
                    other_blacklists,
                    raw_rules_by_type,
                )))
            })
            .await?;
        self.filter_cache.store(snapshot.clone()).await;
        Ok(snapshot)
    }

    /// 主动失效进程内过滤规则与黑名单缓存。
    pub(crate) async fn invalidate_filter_cache(&self) {
        self.filter_cache.invalidate().await;
    }
}

#[async_trait::async_trait]
impl FilterStore for Database {
    async fn filter_snapshot(&self) -> Result<Arc<CompiledFilterSnapshot>> {
        Database::filter_snapshot(self).await
    }

    async fn is_group_enabled(&self, group: &str) -> Result<bool> {
        Database::is_group_enabled(self, group).await
    }

    async fn is_group_manually_enabled(&self, group: &str) -> Result<bool> {
        Database::is_group_manually_enabled(self, group).await
    }

    async fn add_log(&self, level: &str, bot: &str, message: &str) -> Result<()> {
        Database::add_log(self, level, bot, message).await
    }
}

//! Nuono 插件 SeaORM 实体查询扩展。
//!
//! 本 crate 面向需要使用 SeaORM 实体模型与查询构建器的插件，与轻量级核心 SDK [`nuono_plugin`]
//! 物理分离：不引入任何数据库驱动（底层连接池与 SQL 驱动始终由宿主统一持有），仅通过
//! [`DatabaseOrmExt::orm`] 与 [`TransactionOrmExt::orm`] 将 [`nuono_plugin::Database`] 和
//! [`nuono_plugin::db::Transaction`] 适配为 [`sea_orm::ConnectionTrait`]。

#![forbid(unsafe_code)]
#![warn(
    missing_debug_implementations,
    clippy::unwrap_used,
    clippy::exhaustive_enums,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::allow_attributes_without_reason
)]

use nuono_plugin::db::{Database, PluginDatabaseBackend, Transaction};
use sea_orm::{ConnectionTrait, DbBackend, DbErr, ExecResult, QueryResult, Statement};

/// 重导出与宿主版本一致的 SeaORM 接口及派生宏（不含任何数据库驱动）。
pub use sea_orm;

fn map_backend(value: PluginDatabaseBackend) -> DbBackend {
    match value {
        PluginDatabaseBackend::Postgres => DbBackend::Postgres,
        PluginDatabaseBackend::Sqlite => DbBackend::Sqlite,
        _ => DbBackend::Sqlite,
    }
}

/// 包装 [`Database`] 的零成本 SeaORM 连接视图，实现 [`sea_orm::ConnectionTrait`]。
#[derive(Debug, Clone, Copy)]
#[must_use]
pub struct OrmDatabase<'a>(&'a Database);

/// 包装 [`Transaction`] 的零成本 SeaORM 事务视图，实现 [`sea_orm::ConnectionTrait`]。
#[derive(Debug, Clone, Copy)]
#[must_use]
pub struct OrmTransaction<'a>(&'a Transaction);

mod private {
    pub trait Sealed {}

    impl Sealed for nuono_plugin::db::Database {}
    impl Sealed for nuono_plugin::db::Transaction {}
}

/// 为 [`nuono_plugin::Database`] 提供 SeaORM [`ConnectionTrait`] 视图。
pub trait DatabaseOrmExt: private::Sealed {
    /// 返回可用于执行 SeaORM 实体查询与语句的连接视图。
    fn orm(&self) -> OrmDatabase<'_>;
}

impl DatabaseOrmExt for Database {
    fn orm(&self) -> OrmDatabase<'_> {
        OrmDatabase(self)
    }
}

/// 为 [`nuono_plugin::db::Transaction`] 提供 SeaORM [`ConnectionTrait`] 视图。
pub trait TransactionOrmExt: private::Sealed {
    /// 返回绑定到当前事务的 SeaORM 连接视图；事务提交或回滚仍由原 [`Transaction`] 控制。
    fn orm(&self) -> OrmTransaction<'_>;
}

impl TransactionOrmExt for Transaction {
    fn orm(&self) -> OrmTransaction<'_> {
        OrmTransaction(self)
    }
}

#[async_trait::async_trait]
impl ConnectionTrait for OrmDatabase<'_> {
    fn get_database_backend(&self) -> DbBackend {
        map_backend(self.0.backend())
    }

    async fn execute_raw(&self, statement: Statement) -> Result<ExecResult, DbErr> {
        self.0
            .with_store(move |store| async move { Ok(store.orm_execute(statement).await) })
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?
    }

    async fn execute_unprepared(&self, sql: &str) -> Result<ExecResult, DbErr> {
        let sql = sql.to_owned();
        self.0
            .with_store(move |store| async move { Ok(store.orm_execute_unprepared(&sql).await) })
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?
    }

    async fn query_one_raw(&self, statement: Statement) -> Result<Option<QueryResult>, DbErr> {
        Ok(self.query_all_raw(statement).await?.into_iter().next())
    }

    async fn query_all_raw(&self, statement: Statement) -> Result<Vec<QueryResult>, DbErr> {
        self.0
            .with_store(move |store| async move { Ok(store.orm_query(statement).await) })
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?
    }
}

#[async_trait::async_trait]
impl ConnectionTrait for OrmTransaction<'_> {
    fn get_database_backend(&self) -> DbBackend {
        map_backend(self.0.backend())
    }

    async fn execute_raw(&self, statement: Statement) -> Result<ExecResult, DbErr> {
        self.0
            .with_transaction(move |transaction| {
                Box::pin(async move { Ok(transaction.orm_execute(statement).await) })
            })
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?
    }

    async fn execute_unprepared(&self, sql: &str) -> Result<ExecResult, DbErr> {
        let sql = sql.to_owned();
        self.0
            .with_transaction(move |transaction| {
                Box::pin(async move { Ok(transaction.orm_execute_unprepared(&sql).await) })
            })
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?
    }

    async fn query_one_raw(&self, statement: Statement) -> Result<Option<QueryResult>, DbErr> {
        Ok(self.query_all_raw(statement).await?.into_iter().next())
    }

    async fn query_all_raw(&self, statement: Statement) -> Result<Vec<QueryResult>, DbErr> {
        self.0
            .with_transaction(move |transaction| {
                Box::pin(async move { Ok(transaction.orm_query(statement).await) })
            })
            .await
            .map_err(|error| DbErr::Custom(error.to_string()))?
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<OrmDatabase<'static>>();
    assert_send_sync::<OrmTransaction<'static>>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use nuono_app::plugin_data::{PluginDataStore, PluginDataTransaction, PluginSqlValue};
    use nuono_plugin::NuonoResult;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct MockTx {
        backend: PluginDatabaseBackend,
        executed: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl PluginDataTransaction for MockTx {
        fn backend(&self) -> PluginDatabaseBackend {
            self.backend
        }
        async fn get_secret(&self, _key: &str) -> NuonoResult<Option<String>> {
            Ok(None)
        }
        async fn set_secret(&self, _key: &str, _value: &str) -> NuonoResult<()> {
            Ok(())
        }
        async fn execute(&self, _sql: &str, _values: Vec<PluginSqlValue>) -> NuonoResult<u64> {
            Ok(0)
        }
        async fn query_json(
            &self,
            _sql: &str,
            _values: Vec<PluginSqlValue>,
        ) -> NuonoResult<Vec<nuono_plugin::serde_json::Value>> {
            Ok(vec![])
        }
        async fn orm_execute(&self, _statement: Statement) -> Result<ExecResult, DbErr> {
            self.executed.fetch_add(1, Ordering::SeqCst);
            Err(DbErr::Custom("mock-tx-execute".into()))
        }
        async fn orm_query(&self, _statement: Statement) -> Result<Vec<QueryResult>, DbErr> {
            Ok(vec![])
        }
        async fn orm_execute_unprepared(&self, _sql: &str) -> Result<ExecResult, DbErr> {
            self.executed.fetch_add(1, Ordering::SeqCst);
            Err(DbErr::Custom("mock-tx-unprepared".into()))
        }
        async fn commit(self: Box<Self>) -> NuonoResult<()> {
            Ok(())
        }
        async fn rollback(self: Box<Self>) -> NuonoResult<()> {
            Ok(())
        }
    }

    struct MockStore {
        backend: PluginDatabaseBackend,
        executed: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl PluginDataStore for MockStore {
        fn backend(&self) -> PluginDatabaseBackend {
            self.backend
        }
        async fn begin(&self) -> NuonoResult<Box<dyn PluginDataTransaction>> {
            Ok(Box::new(MockTx {
                backend: self.backend,
                executed: self.executed.clone(),
            }))
        }
        async fn get_secret(&self, _key: &str) -> NuonoResult<Option<String>> {
            Ok(None)
        }
        async fn set_secret(&self, _key: &str, _value: &str) -> NuonoResult<()> {
            Ok(())
        }
        async fn delete_secret(&self, _key: &str) -> NuonoResult<()> {
            Ok(())
        }
        async fn migrate(
            &self,
            _namespace: &str,
            _migrations: &[nuono_plugin::PluginMigration],
        ) -> NuonoResult<()> {
            Ok(())
        }
        async fn migrate_backends(
            &self,
            _namespace: &str,
            _migrations: &[nuono_plugin::PluginMigrationForBackend],
        ) -> NuonoResult<()> {
            Ok(())
        }
        async fn execute(&self, _sql: &str, _values: Vec<PluginSqlValue>) -> NuonoResult<u64> {
            Ok(0)
        }
        async fn query_json(
            &self,
            _sql: &str,
            _values: Vec<PluginSqlValue>,
        ) -> NuonoResult<Vec<nuono_plugin::serde_json::Value>> {
            Ok(vec![])
        }
        async fn orm_execute(&self, _statement: Statement) -> Result<ExecResult, DbErr> {
            self.executed.fetch_add(1, Ordering::SeqCst);
            Err(DbErr::Custom("mock-db-execute".into()))
        }
        async fn orm_query(&self, _statement: Statement) -> Result<Vec<QueryResult>, DbErr> {
            Ok(vec![])
        }
        async fn orm_execute_unprepared(&self, _sql: &str) -> Result<ExecResult, DbErr> {
            self.executed.fetch_add(1, Ordering::SeqCst);
            Err(DbErr::Custom("mock-db-unprepared".into()))
        }
    }

    #[tokio::test]
    async fn orm_database_and_transaction_forward_backend_and_queries() {
        let executed = Arc::new(AtomicUsize::new(0));
        let db = Database::new(MockStore {
            backend: PluginDatabaseBackend::Postgres,
            executed: executed.clone(),
        });
        let orm = db.orm();
        assert_eq!(orm.get_database_backend(), DbBackend::Postgres);
        let err = orm
            .execute_raw(Statement::from_string(DbBackend::Postgres, "SELECT 1"))
            .await
            .expect_err("orm execute_raw 应转发到宿主存储");
        assert_eq!(err, DbErr::Custom("mock-db-execute".into()));
        let err = orm
            .execute_unprepared("SELECT 1")
            .await
            .expect_err("orm execute_unprepared 应转发到宿主存储");
        assert_eq!(err, DbErr::Custom("mock-db-unprepared".into()));
        assert!(
            orm.query_one_raw(Statement::from_string(DbBackend::Postgres, "SELECT 1"))
                .await
                .expect("orm query_one_raw 应返回空")
                .is_none()
        );

        let tx = db.begin().await.expect("开启事务");
        let tx_orm = tx.orm();
        assert_eq!(tx_orm.get_database_backend(), DbBackend::Postgres);
        let err = tx_orm
            .execute_raw(Statement::from_string(DbBackend::Postgres, "SELECT 1"))
            .await
            .expect_err("事务 orm execute_raw 应转发到宿主事务");
        assert_eq!(err, DbErr::Custom("mock-tx-execute".into()));
        let err = tx_orm
            .execute_unprepared("SELECT 1")
            .await
            .expect_err("事务 orm execute_unprepared 应转发到宿主事务");
        assert_eq!(err, DbErr::Custom("mock-tx-unprepared".into()));
        assert!(
            tx_orm
                .query_one_raw(Statement::from_string(DbBackend::Postgres, "SELECT 1"))
                .await
                .expect("事务 orm query_one_raw 应返回空")
                .is_none()
        );
        tx.commit().await.expect("提交事务");

        assert_eq!(executed.load(Ordering::SeqCst), 4);
    }
}

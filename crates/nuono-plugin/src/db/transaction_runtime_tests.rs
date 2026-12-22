use super::*;
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

struct ReadDrop(Option<tokio::sync::oneshot::Sender<()>>);
impl Drop for ReadDrop {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}
struct TestTransaction {
    started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    dropped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    disposed: Arc<AtomicUsize>,
}
impl Drop for TestTransaction {
    fn drop(&mut self) {
        self.disposed.fetch_add(1, Ordering::SeqCst);
    }
}
#[async_trait::async_trait]
impl PluginDataTransaction for TestTransaction {
    fn backend(&self) -> PluginDatabaseBackend {
        PluginDatabaseBackend::Postgres
    }
    async fn get_secret(&self, key: &str) -> Result<Option<String>> {
        if key == "pending" {
            let _guard = ReadDrop(self.dropped.lock().unwrap().take());
            self.started
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(())
                .unwrap();
            std::future::pending::<Result<Option<String>>>().await
        } else {
            Ok(Some(
                std::thread::current()
                    .name()
                    .unwrap_or("unnamed")
                    .to_owned(),
            ))
        }
    }
    async fn execute(&self, _sql: &str, _values: Vec<PluginSqlValue>) -> Result<u64> {
        Ok(1)
    }
    async fn query_json(
        &self,
        _sql: &str,
        _values: Vec<PluginSqlValue>,
    ) -> Result<Vec<serde_json::Value>> {
        Ok(vec![])
    }
    async fn commit(self: Box<Self>) -> Result<()> {
        Ok(())
    }
    async fn rollback(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}
fn port(disposed: Arc<AtomicUsize>) -> TestTransaction {
    TestTransaction {
        started: Mutex::new(None),
        dropped: Mutex::new(None),
        disposed,
    }
}

#[test]
fn transaction_read_uses_captured_host_runtime() {
    let host = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("transaction-host")
        .enable_all()
        .build()
        .unwrap();
    let caller = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let disposed = Arc::new(AtomicUsize::new(0));
    let transaction = host.block_on(async {
        Transaction::new(
            Box::new(port(disposed.clone())),
            crate::runtime::RuntimeExecutor::current(),
        )
    });
    caller.block_on(async {
        assert_eq!(transaction.backend, PluginDatabaseBackend::Postgres);
        assert_eq!(
            transaction.get_secret("thread").await.unwrap().as_deref(),
            Some("transaction-host")
        );
        transaction.commit().await.unwrap();
    });
    assert_eq!(disposed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancelled_transaction_read_drops_host_operation_and_releases_mutex() {
    let disposed = Arc::new(AtomicUsize::new(0));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let transaction = Arc::new(Transaction::new(
        Box::new(TestTransaction {
            started: Mutex::new(Some(started_tx)),
            dropped: Mutex::new(Some(dropped_tx)),
            disposed: disposed.clone(),
        }),
        crate::runtime::RuntimeExecutor::current(),
    ));
    let pending = transaction.clone();
    let receipt = tokio::spawn(async move { pending.get_secret("pending").await });
    tokio::time::timeout(Duration::from_secs(2), started_rx)
        .await
        .unwrap()
        .unwrap();
    receipt.abort();
    let _ = receipt.await;
    tokio::time::timeout(Duration::from_secs(2), dropped_rx)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        transaction.execute("after-cancel", vec![]),
    )
    .await
    .unwrap()
    .unwrap();
    Arc::try_unwrap(transaction)
        .expect("cancelled host read must release its transaction")
        .rollback()
        .await
        .unwrap();
    assert_eq!(disposed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn closed_transaction_rejects_further_reads() {
    let disposed = Arc::new(AtomicUsize::new(0));
    let transaction = Transaction::new(
        Box::new(port(disposed.clone())),
        crate::runtime::RuntimeExecutor::current(),
    );
    drop(transaction.inner.lock().await.take());
    let error = transaction.get_secret("never-read").await.unwrap_err();
    assert!(matches!(error, nuono_error::NuonoError::DatabaseQuery(_)));
    assert_eq!(disposed.load(Ordering::SeqCst), 1);
}

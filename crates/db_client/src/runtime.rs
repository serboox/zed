use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::task::Poll;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::runtime::{Handle, Runtime};

use crate::QUERY_TIMEOUT;
use crate::interrupt::{Interrupt, Interrupted};
use crate::provider::{DbProvider, RowSink};
use crate::read_only::NotARead;
use crate::schema::{
    CheckConstraintInfo, ColumnInfo, DatabaseInfo, EventInfo, FkInfo, ForeignKey, IndexInfo,
    ProcedureInfo, QueryResult, SequenceInfo, TableInfo, TriggerInfo, UserInfo,
};

fn runtime() -> Result<&'static Runtime> {
    static RUNTIME: OnceLock<std::result::Result<Runtime, String>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .thread_name("db-client-tokio")
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| anyhow::anyhow!("failed to initialize database runtime: {error}"))
}

/// Awaits a spawned Tokio task, aborting it if this future is dropped.
///
/// A bare `JoinHandle` detaches its task on drop, so a caller that gives up --
/// a cancelled GPUI task, a disconnected connection -- would leave the database
/// call running, holding the pool's permit and keeping the provider alive. That
/// is what lets a wedged query outlive the connection it belongs to.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T> Future for AbortOnDrop<T> {
    type Output = std::result::Result<T, tokio::task::JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

/// Drives `future` to completion on the shared Tokio runtime.
///
/// The database backends (sqlx, redis, reqwest) need a Tokio reactor for their
/// socket I/O and background pool tasks. GPUI's executor is not Tokio, so these
/// futures must run here instead of on the calling executor — otherwise they
/// panic with "this functionality requires a Tokio context".
pub async fn on_runtime<T, F>(future: F) -> Result<T>
where
    F: Future<Output = Result<T>> + Send + 'static,
    T: Send + 'static,
{
    on_runtime_with_timeout(QUERY_TIMEOUT, future).await
}

/// Core of [`on_runtime`], taking the timeout explicitly so tests can exercise
/// the timeout-error path with a short duration instead of waiting out the
/// real 30-minute `QUERY_TIMEOUT`.
async fn on_runtime_with_timeout<T, F>(timeout: std::time::Duration, future: F) -> Result<T>
where
    F: Future<Output = Result<T>> + Send + 'static,
    T: Send + 'static,
{
    let handle: Handle = runtime()?.handle().clone();
    let bounded = async move {
        match tokio::time::timeout(timeout, future).await {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!(
                "Database call timed out after {} minutes",
                timeout.as_secs() / 60
            )),
        }
    };
    match AbortOnDrop(handle.spawn(bounded)).await {
        Ok(output) => output,
        Err(join_error) if join_error.is_cancelled() => {
            Err(anyhow::anyhow!("database call was cancelled"))
        }
        Err(join_error) => Err(anyhow::anyhow!("database task failed: {join_error}")),
    }
}

/// How many chunks of rows may wait between the runtime and whoever writes them.
const STREAM_CHUNKS_IN_FLIGHT: usize = 4;
const STREAM_CHUNK_ROWS: usize = 256;
/// Bounds a chunk of wide rows, which reaches this long before the row count.
const STREAM_CHUNK_BYTES: usize = 1024 * 1024;

#[derive(Default)]
struct StreamedChunk {
    columns: Option<Vec<String>>,
    rows: Vec<Vec<Option<String>>>,
    bytes: usize,
}

impl StreamedChunk {
    fn is_empty(&self) -> bool {
        self.columns.is_none() && self.rows.is_empty()
    }

    fn is_full(&self) -> bool {
        self.rows.len() >= STREAM_CHUNK_ROWS || self.bytes >= STREAM_CHUNK_BYTES
    }
}

/// The runtime's end of a stream of rows whose real sink lives on the caller's
/// side and cannot be sent across, since it is only borrowed.
struct ChunkSender {
    sender: smol::channel::Sender<StreamedChunk>,
    chunk: StreamedChunk,
}

impl ChunkSender {
    fn hand_over(&mut self) -> Result<()> {
        if self.chunk.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::take(&mut self.chunk);
        let chunk = match self.sender.try_send(chunk) {
            Ok(()) => return Ok(()),
            Err(smol::channel::TrySendError::Full(chunk)) => chunk,
            Err(smol::channel::TrySendError::Closed(_)) => {
                anyhow::bail!("the reader of the rows has stopped")
            }
        };
        // `block_in_place` hands this worker's other tasks to another thread. A
        // plain blocking send on a runtime of two workers would let two slow
        // exports stop every other database call, a cancel included.
        tokio::task::block_in_place(|| self.sender.send_blocking(chunk))
            .map_err(|_| anyhow::anyhow!("the reader of the rows has stopped"))
    }

    fn hand_over_when_due(&mut self) -> Result<()> {
        // An idle reader gets the rows at once, so a slow query is not held back
        // until a whole chunk of it has arrived.
        if self.chunk.is_full() || self.sender.is_empty() {
            self.hand_over()?;
        }
        Ok(())
    }
}

impl RowSink for ChunkSender {
    fn write_columns(&mut self, columns: &[String]) -> Result<()> {
        self.chunk.columns = Some(columns.to_vec());
        self.hand_over_when_due()
    }

    fn write_row(&mut self, row: &[Option<String>]) -> Result<()> {
        self.chunk.bytes += row.iter().flatten().map(|cell| cell.len()).sum::<usize>();
        self.chunk.rows.push(row.to_vec());
        self.hand_over_when_due()
    }
}

/// Runs `query` on the runtime and hands what it writes to `sink`, which stays
/// on the caller's side.
async fn stream_across(
    sink: &mut dyn RowSink,
    query: impl FnOnce(ChunkSender) -> BoxFuture<'static, Result<u64>> + Send,
) -> Result<u64> {
    let (sender, receiver) = smol::channel::bounded(STREAM_CHUNKS_IN_FLIGHT);
    let query = on_runtime(query(ChunkSender {
        sender,
        chunk: StreamedChunk::default(),
    }));
    // Ending early drops the receiver, which makes the driver's next write
    // fail. The driver is then waited for rather than aborted: it has a held
    // transaction to put back.
    let delivery = async move {
        while let Ok(chunk) = receiver.recv().await {
            if let Some(columns) = &chunk.columns {
                sink.write_columns(columns)?;
            }
            for row in &chunk.rows {
                sink.write_row(row)?;
            }
            sink.ready_for_more().await?;
        }
        anyhow::Ok(())
    };
    let (row_count, delivered) = futures::join!(query, delivery);
    delivered?;
    row_count
}

/// Wraps a concrete [`DbProvider`] so every call runs on the shared Tokio
/// runtime via [`on_runtime`]. Consumers hold this behind `Arc<dyn DbProvider>`
/// and stay unaware that the backends require Tokio.
pub struct RuntimeProvider {
    inner: Arc<dyn DbProvider>,
}

impl RuntimeProvider {
    pub fn new(inner: Arc<dyn DbProvider>) -> Self {
        Self { inner }
    }
}

// A method left out here compiles and falls back to the trait's default, which
// answers "nothing there" or refuses without ever asking the driver. The lint
// makes that an error.
#[deny(clippy::missing_trait_methods)]
#[async_trait]
impl DbProvider for RuntimeProvider {
    async fn ping(&self) -> Result<()> {
        let inner = self.inner.clone();
        on_runtime(async move { inner.ping().await }).await
    }

    fn holds_transactions(&self) -> bool {
        self.inner.holds_transactions()
    }

    fn take_notes(&self, sql: &str) -> Vec<String> {
        self.inner.take_notes(sql)
    }

    fn can_interrupt(&self) -> bool {
        self.inner.can_interrupt()
    }

    async fn interrupt(&self, how: Interrupt) -> Result<Interrupted> {
        let inner = self.inner.clone();
        on_runtime(async move { inner.interrupt(how).await }).await
    }

    async fn begin_transaction(
        &self,
        database: &str,
        abandoned_after: Option<Duration>,
    ) -> Result<()> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        on_runtime(async move { inner.begin_transaction(&database, abandoned_after).await }).await
    }

    async fn commit_transaction(&self) -> Result<()> {
        let inner = self.inner.clone();
        on_runtime(async move { inner.commit_transaction().await }).await
    }

    async fn rollback_transaction(&self) -> Result<()> {
        let inner = self.inner.clone();
        on_runtime(async move { inner.rollback_transaction().await }).await
    }

    /// Answered here rather than on the runtime: it reads a remembered instant
    /// and talks to nothing, so sending it through the runtime would cost a
    /// hop for a field read -- and this is asked on every frame that draws the
    /// transaction's age.
    fn transaction_open_since(&self) -> Option<std::time::Instant> {
        self.inner.transaction_open_since()
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        let inner = self.inner.clone();
        on_runtime(async move { inner.list_databases().await }).await
    }

    async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        on_runtime(async move { inner.list_tables(&database).await }).await
    }

    async fn describe_table(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let table = table.to_owned();
        on_runtime(async move { inner.describe_table(&database, &table).await }).await
    }

    async fn describe_database(
        &self,
        database: &str,
        tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let tables = tables.to_vec();
        on_runtime(async move { inner.describe_database(&database, &tables).await }).await
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let sql = sql.to_owned();
        on_runtime(async move { inner.execute_query(&database, &sql).await }).await
    }

    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let query = query.to_owned();
        on_runtime(async move { inner.execute_read_only(&database, &query).await }).await
    }

    async fn execute_guarded(&self, database: &str, sql: &str) -> Result<QueryResult> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let sql = sql.to_owned();
        on_runtime(async move { inner.execute_guarded(&database, &sql).await }).await
    }

    async fn execute_query_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let sql = sql.to_owned();
        stream_across(sink, |mut rows| {
            Box::pin(async move {
                let row_count = inner
                    .execute_query_streaming(&database, &sql, &mut rows)
                    .await?;
                rows.hand_over()?;
                Ok(row_count)
            })
        })
        .await
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let sql = sql.to_owned();
        stream_across(sink, |mut rows| {
            Box::pin(async move {
                let row_count = inner
                    .execute_guarded_streaming(&database, &sql, &mut rows)
                    .await?;
                rows.hand_over()?;
                Ok(row_count)
            })
        })
        .await
    }

    async fn get_table_ddl(&self, database: &str, table: &str) -> Result<String> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let table = table.to_owned();
        on_runtime(async move { inner.get_table_ddl(&database, &table).await }).await
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        on_runtime(async move { inner.get_database_ddl(&database).await }).await
    }

    async fn list_views(&self, database: &str) -> Result<Vec<String>> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        on_runtime(async move { inner.list_views(&database).await }).await
    }

    async fn list_indexes(&self, database: &str, table: &str) -> Result<Vec<IndexInfo>> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let table = table.to_owned();
        on_runtime(async move { inner.list_indexes(&database, &table).await }).await
    }

    async fn list_foreign_keys(&self, database: &str, table: &str) -> Result<Vec<FkInfo>> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let table = table.to_owned();
        on_runtime(async move { inner.list_foreign_keys(&database, &table).await }).await
    }

    async fn list_keys_between_tables(&self, database: &str) -> Result<Vec<ForeignKey>> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        on_runtime(async move { inner.list_keys_between_tables(&database).await }).await
    }

    async fn list_check_constraints(
        &self,
        database: &str,
        table: &str,
    ) -> Result<Vec<CheckConstraintInfo>> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let table = table.to_owned();
        on_runtime(async move { inner.list_check_constraints(&database, &table).await }).await
    }

    async fn list_procedures(&self, database: &str) -> Result<Vec<ProcedureInfo>> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        on_runtime(async move { inner.list_procedures(&database).await }).await
    }

    async fn list_triggers(&self, database: &str, table: &str) -> Result<Vec<TriggerInfo>> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let table = table.to_owned();
        on_runtime(async move { inner.list_triggers(&database, &table).await }).await
    }

    async fn list_sequences(&self, database: &str) -> Result<Vec<SequenceInfo>> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        on_runtime(async move { inner.list_sequences(&database).await }).await
    }

    async fn list_events(&self, database: &str) -> Result<Vec<EventInfo>> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        on_runtime(async move { inner.list_events(&database).await }).await
    }

    async fn list_users(&self) -> Result<Vec<UserInfo>> {
        let inner = self.inner.clone();
        on_runtime(async move { inner.list_users().await }).await
    }

    async fn truncate_table(&self, database: &str, table: &str) -> Result<()> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let table = table.to_owned();
        on_runtime(async move { inner.truncate_table(&database, &table).await }).await
    }

    async fn drop_table(&self, database: &str, table: &str) -> Result<()> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let table = table.to_owned();
        on_runtime(async move { inner.drop_table(&database, &table).await }).await
    }

    async fn rename_table(&self, database: &str, old_name: &str, new_name: &str) -> Result<()> {
        let inner = self.inner.clone();
        let database = database.to_owned();
        let old_name = old_name.to_owned();
        let new_name = new_name.to_owned();
        on_runtime(async move { inner.rename_table(&database, &old_name, &new_name).await }).await
    }

    async fn get_record(
        &self,
        namespace: &str,
        set: &str,
        key: &str,
    ) -> Result<Option<Vec<(String, String)>>> {
        let inner = self.inner.clone();
        let namespace = namespace.to_owned();
        let set = set.to_owned();
        let key = key.to_owned();
        on_runtime(async move { inner.get_record(&namespace, &set, &key).await }).await
    }

    async fn put_record(
        &self,
        namespace: &str,
        set: &str,
        key: &str,
        bins: &[(String, String)],
    ) -> Result<()> {
        let inner = self.inner.clone();
        let namespace = namespace.to_owned();
        let set = set.to_owned();
        let key = key.to_owned();
        let bins = bins.to_vec();
        on_runtime(async move { inner.put_record(&namespace, &set, &key, &bins).await }).await
    }

    async fn scan_records(&self, namespace: &str, set: &str, limit: usize) -> Result<QueryResult> {
        let inner = self.inner.clone();
        let namespace = namespace.to_owned();
        let set = set.to_owned();
        on_runtime(async move { inner.scan_records(&namespace, &set, limit).await }).await
    }
}

/// The provider of a connection marked read-only.
///
/// Whoever holds a connection's provider holds this one, so an export, a copy
/// or a comparison cannot forget that the connection must not write: the
/// ordinary calls run guarded here, and those that only write are refused.
pub struct ReadOnlyProvider {
    inner: Arc<dyn DbProvider>,
}

impl ReadOnlyProvider {
    pub fn new(inner: Arc<dyn DbProvider>) -> Self {
        Self { inner }
    }
}

fn refuse_to_write<T>() -> Result<T> {
    Err(NotARead("the connection is read-only, so nothing can be written over it".into()).into())
}

// A method left out here would run the trait's default instead of the driver's.
#[deny(clippy::missing_trait_methods)]
#[async_trait]
impl DbProvider for ReadOnlyProvider {
    async fn ping(&self) -> Result<()> {
        self.inner.ping().await
    }

    async fn execute_query(&self, database: &str, sql: &str) -> Result<QueryResult> {
        self.inner.execute_guarded(database, sql).await
    }

    async fn execute_guarded(&self, database: &str, sql: &str) -> Result<QueryResult> {
        self.inner.execute_guarded(database, sql).await
    }

    async fn execute_read_only(&self, database: &str, query: &str) -> Result<QueryResult> {
        self.inner.execute_read_only(database, query).await
    }

    async fn execute_query_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.inner
            .execute_guarded_streaming(database, sql, sink)
            .await
    }

    async fn execute_guarded_streaming(
        &self,
        database: &str,
        sql: &str,
        sink: &mut dyn RowSink,
    ) -> Result<u64> {
        self.inner
            .execute_guarded_streaming(database, sql, sink)
            .await
    }

    fn holds_transactions(&self) -> bool {
        self.inner.holds_transactions()
    }

    async fn begin_transaction(
        &self,
        _database: &str,
        _abandoned_after: Option<Duration>,
    ) -> Result<()> {
        refuse_to_write()
    }

    async fn commit_transaction(&self) -> Result<()> {
        self.inner.commit_transaction().await
    }

    async fn rollback_transaction(&self) -> Result<()> {
        self.inner.rollback_transaction().await
    }

    fn transaction_open_since(&self) -> Option<std::time::Instant> {
        self.inner.transaction_open_since()
    }

    fn take_notes(&self, sql: &str) -> Vec<String> {
        self.inner.take_notes(sql)
    }

    fn can_interrupt(&self) -> bool {
        self.inner.can_interrupt()
    }

    async fn interrupt(&self, how: Interrupt) -> Result<Interrupted> {
        self.inner.interrupt(how).await
    }

    async fn truncate_table(&self, _database: &str, _table: &str) -> Result<()> {
        refuse_to_write()
    }

    async fn drop_table(&self, _database: &str, _table: &str) -> Result<()> {
        refuse_to_write()
    }

    async fn rename_table(&self, _database: &str, _old_name: &str, _new_name: &str) -> Result<()> {
        refuse_to_write()
    }

    async fn get_record(
        &self,
        namespace: &str,
        set: &str,
        key: &str,
    ) -> Result<Option<Vec<(String, String)>>> {
        self.inner.get_record(namespace, set, key).await
    }

    async fn put_record(
        &self,
        _namespace: &str,
        _set: &str,
        _key: &str,
        _bins: &[(String, String)],
    ) -> Result<()> {
        refuse_to_write()
    }

    async fn scan_records(&self, namespace: &str, set: &str, limit: usize) -> Result<QueryResult> {
        self.inner.scan_records(namespace, set, limit).await
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        self.inner.list_databases().await
    }

    async fn describe_database(
        &self,
        database: &str,
        tables: &[String],
    ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
        self.inner.describe_database(database, tables).await
    }

    async fn list_users(&self) -> Result<Vec<UserInfo>> {
        self.inner.list_users().await
    }

    async fn list_tables(&self, database: &str) -> Result<Vec<TableInfo>> {
        self.inner.list_tables(database).await
    }

    async fn get_database_ddl(&self, database: &str) -> Result<String> {
        self.inner.get_database_ddl(database).await
    }

    async fn list_views(&self, database: &str) -> Result<Vec<String>> {
        self.inner.list_views(database).await
    }

    async fn list_procedures(&self, database: &str) -> Result<Vec<ProcedureInfo>> {
        self.inner.list_procedures(database).await
    }

    async fn list_sequences(&self, database: &str) -> Result<Vec<SequenceInfo>> {
        self.inner.list_sequences(database).await
    }

    async fn list_events(&self, database: &str) -> Result<Vec<EventInfo>> {
        self.inner.list_events(database).await
    }

    async fn describe_table(&self, database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        self.inner.describe_table(database, table).await
    }

    async fn get_table_ddl(&self, database: &str, table: &str) -> Result<String> {
        self.inner.get_table_ddl(database, table).await
    }

    async fn list_indexes(&self, database: &str, table: &str) -> Result<Vec<IndexInfo>> {
        self.inner.list_indexes(database, table).await
    }

    async fn list_foreign_keys(&self, database: &str, table: &str) -> Result<Vec<FkInfo>> {
        self.inner.list_foreign_keys(database, table).await
    }

    async fn list_keys_between_tables(&self, database: &str) -> Result<Vec<ForeignKey>> {
        self.inner.list_keys_between_tables(database).await
    }

    async fn list_check_constraints(
        &self,
        database: &str,
        table: &str,
    ) -> Result<Vec<CheckConstraintInfo>> {
        self.inner.list_check_constraints(database, table).await
    }

    async fn list_triggers(&self, database: &str, table: &str) -> Result<Vec<TriggerInfo>> {
        self.inner.list_triggers(database, table).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[allow(
        clippy::disallowed_methods,
        reason = "these tests wait for real threads and have no GPUI executor"
    )]
    fn real_time(duration: Duration) -> smol::Timer {
        smol::Timer::after(duration)
    }

    #[test]
    fn on_runtime_drives_future_without_ambient_tokio() {
        // Plain block_on: no ambient Tokio runtime, mirroring GPUI's executor.
        let result = futures::executor::block_on(on_runtime(async {
            // tokio::spawn panics outside a runtime context, so its success
            // proves on_runtime placed us inside the shared Tokio runtime.
            let value = tokio::spawn(async { 21 * 2 })
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
            anyhow::Ok(value)
        }));
        assert_eq!(result.unwrap(), 42);
    }

    #[test]
    fn on_runtime_propagates_inner_error() {
        let result: Result<()> =
            futures::executor::block_on(on_runtime(async { anyhow::bail!("inner failure") }));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("inner failure"));
    }

    #[test]
    fn on_runtime_aborts_a_call_that_never_resolves_once_its_timeout_elapses() {
        // A future that never completes stands in for a query that hangs on
        // an unresponsive server. Uses a short custom timeout rather than the
        // real 30-minute QUERY_TIMEOUT so the test itself completes quickly.
        let result: Result<()> = futures::executor::block_on(on_runtime_with_timeout(
            std::time::Duration::from_millis(50),
            std::future::pending(),
        ));
        let message = result.unwrap_err().to_string();
        assert!(
            message.contains("timed out"),
            "expected a timeout error, got: {message}"
        );
    }

    #[test]
    fn dropping_the_caller_aborts_the_spawned_database_call() {
        use futures::FutureExt as _;

        fn slow_call(reached_end: Arc<AtomicBool>) -> impl Future<Output = Result<()>> {
            on_runtime(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                reached_end.store(true, Ordering::SeqCst);
                anyhow::Ok(())
            })
        }

        // Awaited to completion the call reaches its end, so the flag itself is
        // a sound signal for the dropped case below.
        let completed = Arc::new(AtomicBool::new(false));
        futures::executor::block_on(slow_call(completed.clone())).expect("call");
        assert!(completed.load(Ordering::SeqCst));

        // `now_or_never` polls once and drops the future, standing in for a
        // caller that gave up mid-call.
        let abandoned = Arc::new(AtomicBool::new(false));
        assert!(slow_call(abandoned.clone()).now_or_never().is_none());
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(
            !abandoned.load(Ordering::SeqCst),
            "dropping the caller must abort the Tokio task, not detach it"
        );
    }

    struct TokioProbeProvider {
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl TokioProbeProvider {
        async fn assert_in_tokio(&self, method: &str) -> Result<()> {
            self.calls.lock().expect("poisoned").push(method.to_owned());
            // Panics if not on a Tokio runtime, so reaching Ok proves the
            // RuntimeProvider wrapper routed this call onto Tokio.
            tokio::spawn(async {})
                .await
                .map_err(|error| anyhow::anyhow!(error))?;
            Ok(())
        }
    }

    #[async_trait]
    impl DbProvider for TokioProbeProvider {
        async fn ping(&self) -> Result<()> {
            self.assert_in_tokio("ping").await
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            self.assert_in_tokio("list_databases").await?;
            Ok(Vec::new())
        }
        async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
            self.assert_in_tokio("list_tables").await?;
            Ok(Vec::new())
        }
        async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
            self.assert_in_tokio("describe_table").await?;
            Ok(Vec::new())
        }
        async fn execute_query(&self, _database: &str, _sql: &str) -> Result<QueryResult> {
            self.assert_in_tokio("execute_query").await?;
            Ok(QueryResult {
                raw_documents: None,
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, _table: &str) -> Result<String> {
            self.assert_in_tokio("get_table_ddl").await?;
            Ok(String::new())
        }
        fn can_interrupt(&self) -> bool {
            true
        }
        async fn interrupt(&self, _how: Interrupt) -> Result<Interrupted> {
            self.assert_in_tokio("interrupt").await?;
            Ok(Interrupted::Requested)
        }
    }

    #[test]
    fn runtime_provider_routes_calls_through_tokio() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let probe = Arc::new(TokioProbeProvider {
            calls: calls.clone(),
        });
        let provider = RuntimeProvider::new(probe);

        // block_on with no ambient Tokio runtime: every delegated call would
        // panic unless RuntimeProvider moved it onto the shared runtime.
        futures::executor::block_on(async {
            provider.ping().await.expect("ping");
            provider.list_databases().await.expect("list_databases");
            provider.list_tables("db").await.expect("list_tables");
            provider
                .describe_table("db", "t")
                .await
                .expect("describe_table");
            provider
                .execute_query("db", "SELECT 1")
                .await
                .expect("query");
            assert!(
                provider.can_interrupt(),
                "what the wrapped provider can do is not lost behind the wrapper"
            );
            assert_eq!(
                provider
                    .interrupt(Interrupt::Statement)
                    .await
                    .expect("interrupt"),
                Interrupted::Requested
            );
        });

        let recorded = calls.lock().expect("poisoned").clone();
        assert_eq!(
            recorded,
            vec![
                "ping",
                "list_databases",
                "list_tables",
                "describe_table",
                "execute_query",
                "interrupt",
            ]
        );
    }

    #[test]
    fn every_method_of_the_provider_is_forwarded() {
        fn methods_of(source: &str, opening: &str) -> Vec<String> {
            let body = source.split_once(opening).expect("block opens").1;
            let body = body.split_once("\n}\n").expect("block closes").0;
            body.lines()
                .filter_map(|line| {
                    let line = line.strip_prefix("    ")?;
                    let line = line.strip_prefix("async ").unwrap_or(line);
                    let name = line.strip_prefix("fn ")?;
                    Some(name.split(['(', '<']).next()?.to_string())
                })
                .collect()
        }

        let offered = methods_of(
            include_str!("provider.rs"),
            "pub trait DbProvider: Send + Sync {",
        );
        assert!(offered.len() > 30, "the trait was read: {offered:?}");
        for wrapper in ["RuntimeProvider", "ReadOnlyProvider"] {
            let forwarded = methods_of(
                include_str!("runtime.rs"),
                &format!("impl DbProvider for {wrapper} {{"),
            );
            let forgotten: Vec<&String> = offered
                .iter()
                .filter(|method| !forwarded.contains(method))
                .collect();
            assert!(forgotten.is_empty(), "{wrapper} forgets {forgotten:?}");
        }
    }

    /// Answers every listing with something, and streams as many rows as asked.
    struct ListingProvider {
        rows: usize,
        fail_after_rows: bool,
        rows_written: Arc<AtomicUsize>,
        ended: Arc<AtomicBool>,
    }

    impl ListingProvider {
        fn streaming(rows: usize) -> Self {
            Self {
                rows,
                fail_after_rows: false,
                rows_written: Arc::new(AtomicUsize::new(0)),
                ended: Arc::new(AtomicBool::new(false)),
            }
        }

        fn write_all(&self, sink: &mut dyn RowSink) -> Result<u64> {
            sink.write_columns(&["id".to_string()])?;
            for row in 0..self.rows {
                sink.write_row(&[Some(row.to_string())])?;
                self.rows_written.fetch_add(1, Ordering::SeqCst);
            }
            anyhow::ensure!(!self.fail_after_rows, "the server went away");
            Ok(self.rows as u64)
        }
    }

    #[async_trait]
    impl DbProvider for ListingProvider {
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
            Ok(Vec::new())
        }
        async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
            Ok(Vec::new())
        }
        async fn describe_table(&self, _database: &str, _table: &str) -> Result<Vec<ColumnInfo>> {
            Ok(Vec::new())
        }
        async fn describe_database(
            &self,
            database: &str,
            tables: &[String],
        ) -> Result<HashMap<String, Vec<ColumnInfo>>> {
            Ok(HashMap::from([(
                format!("{database}:{}", tables.join(",")),
                Vec::new(),
            )]))
        }
        async fn execute_query(&self, _database: &str, _sql: &str) -> Result<QueryResult> {
            anyhow::bail!("a stream must not fall back to the capped query")
        }
        async fn execute_query_streaming(
            &self,
            _database: &str,
            _sql: &str,
            sink: &mut dyn RowSink,
        ) -> Result<u64> {
            tokio::task::yield_now().await;
            let outcome = self.write_all(sink);
            self.ended.store(true, Ordering::SeqCst);
            outcome
        }
        async fn execute_guarded(&self, _database: &str, sql: &str) -> Result<QueryResult> {
            Ok(QueryResult {
                raw_documents: None,
                columns: vec![sql.to_string()],
                rows: Vec::new(),
                rows_affected: 0,
                execution_time_ms: 0,
                timing: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, _table: &str) -> Result<String> {
            Ok(String::new())
        }
        async fn list_views(&self, database: &str) -> Result<Vec<String>> {
            Ok(vec![format!("{database}.view")])
        }
        async fn list_foreign_keys(&self, database: &str, table: &str) -> Result<Vec<FkInfo>> {
            Ok(vec![FkInfo {
                name: format!("{database}.{table}"),
                from_column: String::new(),
                to_table: String::new(),
                to_column: String::new(),
            }])
        }
        async fn list_keys_between_tables(&self, database: &str) -> Result<Vec<ForeignKey>> {
            let keys = self.list_foreign_keys(database, "t").await?;
            Ok(ForeignKey::within(database, "t", keys))
        }
        async fn list_check_constraints(
            &self,
            database: &str,
            table: &str,
        ) -> Result<Vec<CheckConstraintInfo>> {
            Ok(vec![CheckConstraintInfo {
                name: format!("{database}.{table}"),
                expression: String::new(),
            }])
        }
        async fn list_sequences(&self, database: &str) -> Result<Vec<SequenceInfo>> {
            Ok(vec![SequenceInfo {
                name: format!("{database}.sequence"),
                current_value: None,
                increment: None,
            }])
        }
        async fn list_events(&self, database: &str) -> Result<Vec<EventInfo>> {
            Ok(vec![EventInfo {
                name: format!("{database}.event"),
                status: None,
                definition: None,
            }])
        }
    }

    #[test]
    fn listings_come_from_the_wrapped_provider() {
        let provider = RuntimeProvider::new(Arc::new(ListingProvider::streaming(0)));
        futures::executor::block_on(async {
            assert_eq!(provider.list_views("db").await.expect("views"), ["db.view"]);
            let keys = provider.list_foreign_keys("db", "t").await.expect("keys");
            assert_eq!(keys[0].name, "db.t");
            let guarded = ReadOnlyProvider::new(Arc::new(RuntimeProvider::new(Arc::new(
                ListingProvider::streaming(0),
            ))));
            for keys in [
                provider.list_keys_between_tables("db").await,
                guarded.list_keys_between_tables("db").await,
            ] {
                assert_eq!(keys.expect("keys")[0].from_table, "t");
            }
            let checks = provider
                .list_check_constraints("db", "t")
                .await
                .expect("checks");
            assert_eq!(checks[0].name, "db.t");
            let sequences = provider.list_sequences("db").await.expect("sequences");
            assert_eq!(sequences[0].name, "db.sequence");
            let events = provider.list_events("db").await.expect("events");
            assert_eq!(events[0].name, "db.event");
            let columns = provider
                .describe_database("db", &["a".to_string(), "b".to_string()])
                .await
                .expect("columns");
            assert!(columns.contains_key("db:a,b"));
        });
    }

    #[test]
    fn a_read_only_connection_sends_everything_the_guarded_way() {
        // Of this provider only the guarded query answers, and a stream that
        // went the ordinary way would bring its three rows along.
        let provider = ReadOnlyProvider::new(Arc::new(RuntimeProvider::new(Arc::new(
            ListingProvider::streaming(3),
        ))));
        futures::executor::block_on(async {
            let answer = provider
                .execute_query("db", "SELECT 1")
                .await
                .expect("the guarded query answers");
            assert_eq!(answer.columns, ["SELECT 1"]);

            let mut sink = CollectingSink::default();
            let row_count = provider
                .execute_query_streaming("db", "SELECT 2", &mut sink)
                .await
                .expect("the guarded stream answers");
            assert_eq!((row_count, sink.rows.len()), (0, 0));
            assert_eq!(sink.columns, ["SELECT 2"]);

            for refused in [
                provider.begin_transaction("db", None).await,
                provider.truncate_table("db", "t").await,
                provider.drop_table("db", "t").await,
                provider.rename_table("db", "t", "u").await,
                provider.put_record("db", "t", "k", &[]).await,
            ] {
                let error = refused.expect_err("nothing is written");
                assert!(crate::read_only::is_refusal(&error), "{error:#}");
            }
            assert_eq!(provider.list_views("db").await.expect("views"), ["db.view"]);
        });
    }

    #[test]
    fn a_driver_that_cannot_guard_a_query_refuses_it() {
        let provider = ReadOnlyProvider::new(Arc::new(TokioProbeProvider {
            calls: Arc::new(Mutex::new(Vec::new())),
        }));
        let mut sink = CollectingSink::default();
        futures::executor::block_on(async {
            assert!(provider.execute_query("db", "SELECT 1").await.is_err());
            assert!(
                provider
                    .execute_query_streaming("db", "SELECT 1", &mut sink)
                    .await
                    .is_err()
            );
        });
    }

    #[derive(Default)]
    struct CollectingSink {
        columns: Vec<String>,
        rows: Vec<String>,
        refuse_after: Option<usize>,
        slow_down: Option<Duration>,
    }

    impl RowSink for CollectingSink {
        fn write_columns(&mut self, columns: &[String]) -> Result<()> {
            assert!(self.rows.is_empty(), "the columns come before the rows");
            self.columns = columns.to_vec();
            Ok(())
        }
        fn write_row(&mut self, row: &[Option<String>]) -> Result<()> {
            if self.refuse_after == Some(self.rows.len()) {
                anyhow::bail!("export cancelled");
            }
            self.rows.extend(row.iter().flatten().cloned());
            Ok(())
        }
        fn ready_for_more(&mut self) -> futures::future::BoxFuture<'_, Result<()>> {
            let slow_down = self.slow_down;
            Box::pin(async move {
                if let Some(slow_down) = slow_down {
                    real_time(slow_down).await;
                }
                Ok(())
            })
        }
    }

    #[test]
    fn a_stream_is_not_cut_at_the_size_of_a_grid_page() {
        let provider = RuntimeProvider::new(Arc::new(ListingProvider::streaming(10_000)));
        let mut sink = CollectingSink::default();
        let row_count = futures::executor::block_on(
            provider.execute_query_streaming("db", "SELECT 1", &mut sink),
        )
        .expect("stream");
        assert_eq!(row_count, 10_000);
        assert_eq!(sink.columns, ["id"]);
        let expected: Vec<String> = (0..10_000).map(|row| row.to_string()).collect();
        assert_eq!(sink.rows, expected);
    }

    #[test]
    fn an_empty_stream_still_says_its_columns() {
        let provider = RuntimeProvider::new(Arc::new(ListingProvider::streaming(0)));
        let mut sink = CollectingSink::default();
        futures::executor::block_on(provider.execute_query_streaming("db", "SELECT 1", &mut sink))
            .expect("stream");
        assert_eq!(sink.columns, ["id"]);
    }

    #[test]
    fn a_slow_reader_holds_the_driver_back() {
        let inner = Arc::new(ListingProvider::streaming(1_000_000));
        let written = inner.rows_written.clone();
        let ended = inner.ended.clone();
        let provider = RuntimeProvider::new(inner);
        let mut sink = CollectingSink {
            slow_down: Some(Duration::from_secs(60)),
            ..Default::default()
        };
        // The reader takes one chunk and then waits, so what the driver manages to
        // write is what fits in between.
        futures::executor::block_on(async {
            let stream = provider.execute_query_streaming("db", "SELECT 1", &mut sink);
            let patience = real_time(Duration::from_millis(500));
            futures::pin_mut!(stream);
            let raced = futures::future::select(stream, patience).await;
            assert!(matches!(raced, futures::future::Either::Right(_)));
            let held = STREAM_CHUNK_ROWS * (STREAM_CHUNKS_IN_FLIGHT + 3);
            assert!(
                written.load(Ordering::SeqCst) <= held,
                "{} rows were written ahead of the reader",
                written.load(Ordering::SeqCst)
            );
        });
        for _ in 0..100 {
            if ended.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            ended.load(Ordering::SeqCst),
            "a caller that gave up must not leave the driver blocked"
        );
    }

    #[test]
    fn a_sink_that_refuses_a_row_stops_the_driver_and_names_the_reason() {
        let inner = Arc::new(ListingProvider::streaming(1_000_000));
        let written = inner.rows_written.clone();
        let ended = inner.ended.clone();
        let provider = RuntimeProvider::new(inner);
        let mut sink = CollectingSink {
            refuse_after: Some(10),
            ..Default::default()
        };
        let error = futures::executor::block_on(
            provider.execute_query_streaming("db", "SELECT 1", &mut sink),
        )
        .expect_err("a refused row ends the stream");
        assert_eq!(error.to_string(), "export cancelled");
        assert_eq!(sink.rows.len(), 10);
        assert!(ended.load(Ordering::SeqCst), "the driver was waited for");
        assert!(written.load(Ordering::SeqCst) < 1_000_000);
    }

    #[test]
    fn an_error_in_the_middle_of_a_stream_reaches_the_caller() {
        let provider = RuntimeProvider::new(Arc::new(ListingProvider {
            fail_after_rows: true,
            ..ListingProvider::streaming(1_000)
        }));
        let mut sink = CollectingSink::default();
        let error = futures::executor::block_on(
            provider.execute_query_streaming("db", "SELECT 1", &mut sink),
        )
        .expect_err("the driver failed");
        assert_eq!(error.to_string(), "the server went away");
    }

    #[test]
    fn two_stalled_streams_leave_the_runtime_able_to_answer() {
        let provider = Arc::new(RuntimeProvider::new(Arc::new(ListingProvider::streaming(
            1_000_000,
        ))));
        let mut stalled: Vec<_> = (0..2)
            .map(|_| {
                let provider = provider.clone();
                Box::pin(async move {
                    let mut sink = CollectingSink {
                        slow_down: Some(Duration::from_secs(60)),
                        ..Default::default()
                    };
                    provider
                        .execute_query_streaming("db", "SELECT 1", &mut sink)
                        .await
                })
            })
            .collect();
        futures::executor::block_on(async {
            for stream in &mut stalled {
                let patience = real_time(Duration::from_millis(200));
                let raced = futures::future::select(stream.as_mut(), patience).await;
                assert!(matches!(raced, futures::future::Either::Right(_)));
            }
            let answer = futures::future::select(
                Box::pin(provider.ping()),
                real_time(Duration::from_secs(5)),
            )
            .await;
            assert!(matches!(answer, futures::future::Either::Left((Ok(()), _))));
        });
    }
}

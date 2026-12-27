use deadpool_postgres::{Manager, ManagerConfig, Object, Pool, RecyclingMethod, Runtime};
use futures_util::TryStreamExt;
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::{ToSql, Type};
use tokio_postgres::{CancelToken, NoTls, Row, SimpleQueryMessage, SimpleQueryRow};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::connection::{DbConnection, TlsMode};
use crate::error::{CoreError, Result};
use crate::postgres::notices::{NoticeConnect, Notices, ServerNotice};
use crate::postgres::tls;
use crate::postgres::tunnel::SshTunnel;

#[derive(Clone)]
pub struct PostgresDriver {
    pool: Pool,
    notices: Notices,
    app_name: String,
    statement_timeout_ms: u32,
    tunnel: Option<Arc<SshTunnel>>,
    external_host: String,
    external_port: u16,
    read_only: bool,
    /// TLS setup of the sessions, reused by the separate connection a cancel request needs.
    tls: Option<MakeRustlsConnect>,
    tls_mode: TlsMode,
    /// The PostgreSQL host as configured, which is the certificate's name even in a tunnel.
    server_host: String,
}

/// Result of `query_text`: the statement's columns with their types and every row as text
/// (`None` for SQL `NULL`). Repeated column names are made unique.
#[derive(Debug, Clone, Default)]
pub struct TextQueryResult {
    pub columns: Vec<(String, Type)>,
    pub rows: Vec<Vec<Option<String>>>,
    /// Rows the statement returned, which can be more than the `MAX_RESULT_ROWS` kept in `rows`.
    pub total_rows: u64,
    /// The SQL left a transaction open and it was rolled back.
    pub rolled_back: bool,
    /// What the server said while the SQL ran, up to `MAX_NOTICES`.
    pub notices: Vec<ServerNotice>,
}

/// Outcome of the last statement of a script.
#[derive(Debug, Default)]
pub struct ScriptResult {
    /// `None` when the statement does not return rows.
    pub columns: Option<Vec<String>>,
    pub rows: Vec<Vec<Option<String>>>,
    /// Rows the statement returned, which can be more than the `MAX_RESULT_ROWS` kept in `rows`.
    pub total_rows: u64,
    /// Rows affected by a statement that does not return rows.
    pub affected: u64,
    /// The SQL left a transaction open and it was rolled back.
    pub rolled_back: bool,
    /// What the server said while the SQL ran, up to `MAX_NOTICES`.
    pub notices: Vec<ServerNotice>,
}

/// Most rows kept in memory for one editor result. The rest is read and discarded, not cancelled,
/// so a statement that writes and returns rows still completes.
pub const MAX_RESULT_ROWS: usize = 10_000;

/// Pool size of a connection's own database.
const MAX_CONNECTIONS: usize = 5;

/// Pool size of each other database opened from a connection.
/// One may hold an open result while another counts its rows, which leaves one for the rest.
const MAX_DATABASE_CONNECTIONS: usize = 3;

/// How long an operation waits for one of the pool's connections before giving up.
const POOL_WAIT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a cancel request may take to reach the server.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(10);

/// Gives repeated column names a numeric suffix (`id`, `id_2`), because result rows are keyed by
/// name and a repeated one would replace the earlier value. A suffix never collides with another
/// column of the same result.
pub(crate) fn unique_column_names<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let names: Vec<&str> = names.collect();
    let mut used: HashSet<String> = HashSet::new();
    names
        .iter()
        .map(|name| {
            let mut unique = name.to_string();
            let mut suffix = 2;
            while used.contains(&unique) || (suffix > 2 && names.contains(&unique.as_str())) {
                unique = format!("{name}_{suffix}");
                suffix += 1;
            }
            used.insert(unique.clone());
            unique
        })
        .collect()
}

/// The name `psql` shows for a type. The result only carries the type's identity, so a length or
/// precision such as `numeric(10,2)` is not known here.
pub(crate) fn type_label(kind: &Type) -> String {
    if let tokio_postgres::types::Kind::Array(item) = kind.kind() {
        return format!("{}[]", type_label(item));
    }
    match kind.name() {
        "int2" => "smallint",
        "int4" => "integer",
        "int8" => "bigint",
        "float4" => "real",
        "float8" => "double precision",
        "bool" => "boolean",
        "varchar" => "character varying",
        "bpchar" => "character",
        "timestamp" => "timestamp without time zone",
        "timestamptz" => "timestamp with time zone",
        "time" => "time without time zone",
        "timetz" => "time with time zone",
        "varbit" => "bit varying",
        name => name,
    }
    .to_string()
}

/// Whether `sql` could leave a transaction open. Only `BEGIN` and `START TRANSACTION` open one, so
/// SQL without either word skips the check in `close_open_transaction`; a false positive only costs
/// that check.
fn may_open_transaction(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    lower.contains("begin") || lower.contains("start")
}

/// Rolls back a transaction that editor SQL left open, before the session returns to the pool.
/// Otherwise the next operation to reuse the session would run inside it and could report as saved
/// something that is never committed. Returns whether there was one.
async fn close_open_transaction(client: Object, sql: &str) -> bool {
    if !may_open_transaction(sql) {
        return false;
    }
    // Outside a transaction block both timestamps are the arrival of this very statement.
    let open = match client
        .simple_query(
            "SELECT pg_catalog.transaction_timestamp() OPERATOR(pg_catalog.<>) \
             pg_catalog.statement_timestamp()",
        )
        .await
    {
        Ok(messages) => messages.iter().any(
            |message| matches!(message, SimpleQueryMessage::Row(row) if row.get(0) == Some("t")),
        ),
        Err(err) => {
            if err.code() != Some(&SqlState::IN_FAILED_SQL_TRANSACTION) {
                // The state is unknown, so the session is closed instead of reused.
                drop(Object::take(client));
                return false;
            }
            true
        }
    };
    if open && client.batch_execute("ROLLBACK").await.is_err() {
        drop(Object::take(client));
    }
    open
}

pub(crate) async fn text_query(
    client: &tokio_postgres::Client,
    sql: &str,
) -> std::result::Result<TextQueryResult, tokio_postgres::Error> {
    let statement = client.prepare(sql).await?;
    let names = unique_column_names(statement.columns().iter().map(|column| column.name()));
    let columns: Vec<(String, Type)> = names
        .into_iter()
        .zip(statement.columns())
        .map(|(name, column)| (name, column.type_().clone()))
        .collect();
    let mut rows = Vec::new();
    let mut total_rows = 0;
    let stream = client.simple_query_raw(sql).await?;
    futures_util::pin_mut!(stream);
    while let Some(message) = stream.try_next().await? {
        if let SimpleQueryMessage::Row(row) = message {
            total_rows += 1;
            if rows.len() < MAX_RESULT_ROWS {
                rows.push(text_row(&row));
            }
        }
    }
    Ok(TextQueryResult {
        columns,
        rows,
        total_rows,
        rolled_back: false,
        notices: Vec::new(),
    })
}

fn text_row(row: &SimpleQueryRow) -> Vec<Option<String>> {
    (0..row.len())
        .map(|index| row.get(index).map(str::to_string))
        .collect()
}

/// Runs a script and keeps only its last statement's outcome, so earlier results never pile up in
/// memory.
async fn script_query(
    client: &tokio_postgres::Client,
    sql: &str,
) -> std::result::Result<ScriptResult, tokio_postgres::Error> {
    let mut last = ScriptResult::default();
    let mut current = ScriptResult::default();
    let stream = client.simple_query_raw(sql).await?;
    futures_util::pin_mut!(stream);
    while let Some(message) = stream.try_next().await? {
        match message {
            SimpleQueryMessage::RowDescription(columns) => {
                current.columns = Some(unique_column_names(columns.iter().map(|c| c.name())));
            }
            SimpleQueryMessage::Row(row) => {
                current.total_rows += 1;
                if current.rows.len() < MAX_RESULT_ROWS {
                    current.rows.push(text_row(&row));
                }
            }
            SimpleQueryMessage::CommandComplete(affected) => {
                current.affected = affected;
                last = std::mem::take(&mut current);
            }
            _ => {}
        }
    }
    Ok(last)
}

/// Startup options sent to every session of a driver (and, through `PGOPTIONS`, to the external
/// backup/restore tools).
pub(crate) fn session_options(statement_timeout_ms: u32, read_only: bool) -> String {
    let mut options = format!("-c statement_timeout={statement_timeout_ms}");
    if read_only {
        options.push_str(" -c default_transaction_read_only=on");
    }
    options
}

#[derive(Debug, Clone)]
pub(crate) struct ExternalTarget {
    pub host: String,
    pub port: u16,
}

impl PostgresDriver {
    pub(crate) async fn client(&self) -> Result<Object> {
        Ok(self.pool.get().await?)
    }

    pub(crate) fn notices(&self) -> &Notices {
        &self.notices
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        conn: &DbConnection,
        password: &str,
        statement_timeout_ms: u32,
        app_name: &str,
        ssh_password: Option<&str>,
        jump_password: Option<&str>,
    ) -> Result<Self> {
        let tunnel = if conn.ssh_enabled {
            Some(Arc::new(
                SshTunnel::open(conn, ssh_password, jump_password).await?,
            ))
        } else {
            None
        };
        Self::open(
            conn,
            password,
            statement_timeout_ms,
            app_name,
            tunnel,
            MAX_CONNECTIONS,
        )
        .await
    }

    /// Opens a session in another database of the same server, through the same SSH tunnel and
    /// with the same timeout, but with a smaller pool.
    pub async fn connect_database(&self, conn: &DbConnection, password: &str) -> Result<Self> {
        Self::open(
            conn,
            password,
            self.statement_timeout_ms,
            &self.app_name,
            self.tunnel.clone(),
            MAX_DATABASE_CONNECTIONS,
        )
        .await
    }

    async fn open(
        conn: &DbConnection,
        password: &str,
        statement_timeout_ms: u32,
        app_name: &str,
        tunnel: Option<Arc<SshTunnel>>,
        max_connections: usize,
    ) -> Result<Self> {
        let tls_mode = conn.tls_mode();
        let tls = tls::make_connector(&tls_mode)?;
        let (host, port) = match &tunnel {
            Some(t) => ("127.0.0.1".to_string(), t.local_port),
            None => (conn.host.clone(), conn.port),
        };

        let mut pg_config = tokio_postgres::Config::new();
        pg_config
            .host(match (&tunnel, &tls_mode) {
                (Some(_), TlsMode::Verify { .. }) => &conn.host,
                _ => &host,
            })
            .port(port)
            .dbname(&conn.database)
            .user(&conn.user)
            .password(password)
            .application_name(app_name)
            .connect_timeout(std::time::Duration::from_secs(10))
            .options(session_options(statement_timeout_ms, conn.read_only));
        // The driver's default would go on in plain text when the server says it has no TLS, which
        // is all an attacker on the path needs to answer to skip the certificate check.
        if matches!(tls_mode, TlsMode::Verify { .. }) {
            pg_config.ssl_mode(tokio_postgres::config::SslMode::Require);
        }
        // Through a tunnel the socket goes to the local listener, but the certificate must still
        // be the one of the real server.
        if tunnel.is_some() && matches!(tls_mode, TlsMode::Verify { .. }) {
            pg_config.hostaddr(std::net::Ipv4Addr::LOCALHOST.into());
        }

        // A read-only session can still be switched back with `SET` from the editor; resetting the
        // setting before a pooled connection is reused brings back the startup value (`on`), so
        // such a change never outlives the statement that made it.
        let recycling_method = if conn.read_only {
            RecyclingMethod::Custom("RESET default_transaction_read_only".to_string())
        } else {
            RecyclingMethod::Fast
        };
        let manager_config = ManagerConfig { recycling_method };
        let notices = Notices::default();
        let manager = match &tls {
            Some(tls) => Manager::from_connect(
                pg_config,
                NoticeConnect {
                    tls: tls.clone(),
                    notices: notices.clone(),
                },
                manager_config,
            ),
            None => Manager::from_connect(
                pg_config,
                NoticeConnect {
                    tls: NoTls,
                    notices: notices.clone(),
                },
                manager_config,
            ),
        };

        let pool = Pool::builder(manager)
            .max_size(max_connections)
            .wait_timeout(Some(POOL_WAIT_TIMEOUT))
            .runtime(Runtime::Tokio1)
            .build()?;

        // Fail fast on bad credentials/unreachable host instead of surfacing the error lazily
        // on the first query.
        let client = pool.get().await?;
        drop(client);

        Ok(Self {
            pool,
            notices,
            app_name: app_name.to_string(),
            statement_timeout_ms,
            tunnel,
            external_host: host,
            external_port: port,
            read_only: conn.read_only,
            tls,
            tls_mode,
            server_host: conn.host.clone(),
        })
    }

    /// Whether sessions were opened with `default_transaction_read_only = on`.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub async fn disconnect(&self) {
        self.pool.close();
    }

    pub async fn query(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>> {
        let client = self.pool.get().await?;
        Ok(client.query(sql, params).await?)
    }

    /// Runs semicolon-separated statements as a single simple-query batch (used for multi-step
    /// DDL like `ALTER TABLE`, wrapped in `BEGIN`/`COMMIT` by the caller so it's atomic).
    pub async fn batch_execute(&self, sql: &str) -> Result<()> {
        let client = self.pool.get().await?;
        client.batch_execute(sql).await?;
        Ok(())
    }

    /// Executes a set of single PostgreSQL statements atomically. The extended query protocol
    /// rejects extra statements hidden in any item, which is important for object editors that
    /// combine a Draco-generated statement with user-reviewed DDL.
    pub async fn execute_transaction(&self, statements: &[&str]) -> Result<()> {
        let mut client = self.pool.get().await?;
        let transaction = client.transaction().await?;
        for statement in statements {
            transaction.execute(*statement, &[]).await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Streams `COPY … FROM STDIN` data (already encoded in the statement's format) inside one
    /// transaction on a single pooled backend. Any server error, or a cancellation through
    /// `cancel_rx`, rolls the whole copy back; on success it returns the rows PostgreSQL copied.
    pub async fn copy_in(
        &self,
        copy_sql: &str,
        chunks: Vec<bytes::Bytes>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<u64> {
        use futures_util::SinkExt;
        let mut client = self.pool.get().await?;
        let cancel_token = client.cancel_token();
        let copy = async {
            let transaction = client.transaction().await?;
            let sink = transaction.copy_in(copy_sql).await?;
            futures_util::pin_mut!(sink);
            for chunk in chunks {
                sink.send(chunk).await?;
            }
            let copied = sink.as_mut().finish().await?;
            transaction.commit().await?;
            Ok(copied)
        };
        self.cancelable(cancel_token, copy, cancel_rx).await
    }

    /// Runs read-only catalog queries on one backend inside a `READ ONLY` transaction with an
    /// empty `search_path`, so every `pg_get_*def` output is fully schema-qualified and does not
    /// depend on the session settings. Each statement receives `params`.
    pub async fn catalog_snapshot(
        &self,
        statements: &[&str],
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Vec<Row>>> {
        let mut client = self.pool.get().await?;
        let transaction = client.build_transaction().read_only(true).start().await?;
        transaction
            .batch_execute("SET LOCAL search_path = ''")
            .await?;
        let mut results = Vec::with_capacity(statements.len());
        for statement in statements {
            results.push(transaction.query(*statement, params).await?);
        }
        transaction.rollback().await?;
        Ok(results)
    }

    /// Same simple-query protocol as `batch_execute`, but keeps each statement's row/command
    /// data instead of discarding it — used by the query editor's "Run as script" so a
    /// multi-statement buffer still shows a result, not just a side effect.
    pub async fn simple_query(&self, sql: &str) -> Result<ScriptResult> {
        let client = self.pool.get().await?;
        let listening = self.notices.listen(&client).await;
        let result = script_query(&client, sql).await;
        let notices = listening.take();
        let rolled_back = close_open_transaction(client, sql).await;
        Ok(ScriptResult {
            rolled_back,
            notices,
            ..result?
        })
    }

    /// Runs a single statement and returns its rows as PostgreSQL's own text output, the same
    /// representation `psql` shows. The binary protocol used by `query` only decodes the Rust
    /// types tokio-postgres knows, so `numeric`, timestamps, `uuid`, `json`, arrays and the like
    /// would come back empty. The statement is prepared first: that yields the column types even
    /// for an empty result and keeps the extended protocol's guarantee that hidden extra
    /// statements are rejected before anything runs.
    pub async fn query_text(&self, sql: &str) -> Result<TextQueryResult> {
        let client = self.pool.get().await?;
        let listening = self.notices.listen(&client).await;
        let result = text_query(&client, sql).await;
        let notices = listening.take();
        let rolled_back = close_open_transaction(client, sql).await;
        Ok(TextQueryResult {
            rolled_back,
            notices,
            ..result?
        })
    }

    /// Cancelable counterpart to `query_text`, used by the query editor.
    pub async fn query_text_cancelable(
        &self,
        sql: &str,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<TextQueryResult> {
        let client = self.pool.get().await?;
        let listening = self.notices.listen(&client).await;
        let cancel_token = client.cancel_token();
        let result = self
            .cancelable(cancel_token, text_query(&client, sql), cancel_rx)
            .await;
        let notices = listening.take();
        let rolled_back = close_open_transaction(client, sql).await;
        Ok(TextQueryResult {
            rolled_back,
            notices,
            ..result?
        })
    }

    /// Runs a query on one pooled backend and cancels that backend if the operation receiver is
    /// signalled. This keeps concurrent queries on the same application connection isolated.
    pub async fn query_cancelable(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<Vec<Row>> {
        let client = self.pool.get().await?;
        let cancel_token = client.cancel_token();
        self.cancelable(cancel_token, client.query(sql, params), cancel_rx)
            .await
    }

    /// Simple-query counterpart to `query_cancelable`, used by multi-statement scripts.
    pub async fn simple_query_cancelable(
        &self,
        sql: &str,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<ScriptResult> {
        let client = self.pool.get().await?;
        let listening = self.notices.listen(&client).await;
        let cancel_token = client.cancel_token();
        let result = self
            .cancelable(cancel_token, script_query(&client, sql), cancel_rx)
            .await;
        let notices = listening.take();
        let rolled_back = close_open_transaction(client, sql).await;
        Ok(ScriptResult {
            rolled_back,
            notices,
            ..result?
        })
    }

    /// Reads at most `limit` rows of one query inside a `READ ONLY` transaction. The cursor makes
    /// PostgreSQL itself refuse anything but a plain query, including a `WITH` that changes data,
    /// and keeps the server from producing the rows beyond the limit.
    pub async fn query_text_read_only(&self, sql: &str, limit: usize) -> Result<TextQueryResult> {
        let mut client = self.pool.get().await?;
        let transaction = client.build_transaction().read_only(true).start().await?;
        transaction
            .execute(
                &format!("DECLARE draco_read NO SCROLL CURSOR FOR {sql}"),
                &[],
            )
            .await?;
        let result = text_query(
            transaction.client(),
            &format!("FETCH FORWARD {limit} FROM draco_read"),
        )
        .await?;
        transaction.rollback().await?;
        Ok(result)
    }

    /// Drives `operation` to completion, cancelling it on the server if the receiver is signalled
    /// first. The operation still runs to its end so the server's cancellation error surfaces.
    pub(crate) async fn cancelable<T>(
        &self,
        cancel_token: CancelToken,
        operation: impl Future<Output = std::result::Result<T, tokio_postgres::Error>>,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<T> {
        // Cancelled while waiting for a pooled connection: a request sent now could reach the
        // server before the statement does and have no effect.
        if *cancel_rx.borrow() {
            return Err(CoreError::Other("operation cancelled".to_string()));
        }
        tokio::pin!(operation);
        let cancellation = async {
            loop {
                if *cancel_rx.borrow() {
                    break true;
                }
                if cancel_rx.changed().await.is_err() {
                    break false;
                }
            }
        };
        tokio::pin!(cancellation);
        tokio::select! {
            result = &mut operation => Ok(result?),
            cancelled = &mut cancellation => {
                if cancelled {
                    self.request_cancel(cancel_token).await;
                }
                Ok(operation.await?)
            }
        }
    }

    /// Asks the server to cancel what one session is running. The request uses its own short-lived
    /// connection, so it works even when every pooled connection is busy. If it fails, the
    /// statement keeps running until it ends or reaches `statement_timeout`.
    async fn request_cancel(&self, token: CancelToken) {
        let request = async {
            match &self.tls {
                Some(tls) => token.cancel_query(tls.clone()).await,
                None => token.cancel_query(NoTls).await,
            }
        };
        match tokio::time::timeout(CANCEL_TIMEOUT, request).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => tracing::warn!("cancel request failed: {err}"),
            Err(_) => tracing::warn!("cancel request timed out"),
        }
    }

    /// `pg_cancel_backend()` for whatever this driver's own connections are currently running —
    /// used to implement the query editor's Cancel button.
    pub async fn cancel_active(&self) -> Result<()> {
        self.query(
            "SELECT pg_cancel_backend(pid) FROM pg_stat_activity \
             WHERE application_name = $1 AND datname = current_database() \
             AND state = 'active' AND pid <> pg_backend_pid()",
            &[&self.app_name],
        )
        .await?;
        Ok(())
    }

    pub fn is_connected(&self) -> bool {
        !self.pool.is_closed()
    }

    /// Returns the endpoint that command-line PostgreSQL tools must use. For an SSH
    /// connection this is the local listener kept alive by this driver.
    pub(crate) fn external_target(&self) -> ExternalTarget {
        match &self.tunnel {
            Some(tunnel) => ExternalTarget {
                host: "127.0.0.1".to_string(),
                port: tunnel.local_port,
            },
            None => ExternalTarget {
                host: self.external_host.clone(),
                port: self.external_port,
            },
        }
    }

    /// The libpq environment that gives the command-line tools this driver's endpoint and TLS
    /// mode. `sslrootcert=system` needs libpq 16; older versions fail instead of not verifying.
    pub(crate) fn external_environment(&self) -> Vec<(&'static str, String)> {
        let target = self.external_target();
        let mut variables = vec![("PGPORT", target.port.to_string())];
        match &self.tls_mode {
            TlsMode::Verify { ca_path } => {
                variables.push(("PGHOST", self.server_host.clone()));
                if self.tunnel.is_some() {
                    variables.push(("PGHOSTADDR", target.host));
                }
                variables.push(("PGSSLMODE", "verify-full".to_string()));
                let roots = ca_path.clone().unwrap_or_else(|| "system".to_string());
                variables.push(("PGSSLROOTCERT", roots));
            }
            mode => {
                variables.push(("PGHOST", target.host));
                let mode = if *mode == TlsMode::Disabled {
                    "disable"
                } else {
                    "require"
                };
                variables.push(("PGSSLMODE", mode.to_string()));
            }
        }
        variables
    }
}

pub async fn test_connection(conn: &DbConnection, password: &str) -> Result<()> {
    test_connection_with_ssh(conn, password, None, None).await
}

pub async fn test_connection_with_ssh(
    conn: &DbConnection,
    password: &str,
    ssh_password: Option<&str>,
    jump_password: Option<&str>,
) -> Result<()> {
    let driver = PostgresDriver::connect(
        conn,
        password,
        30_000,
        "draco-test",
        ssh_password,
        jump_password,
    )
    .await?;
    driver.disconnect().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_column_names_become_unique_without_colliding() {
        let unique = |names: &[&str]| unique_column_names(names.iter().copied());
        assert_eq!(unique(&["id", "name"]), ["id", "name"]);
        assert_eq!(unique(&["id", "id", "id"]), ["id", "id_2", "id_3"]);
        assert_eq!(unique(&["id", "id", "id_2"]), ["id", "id_3", "id_2"]);
        assert_eq!(unique(&["id_2", "id", "id"]), ["id_2", "id", "id_3"]);
        assert_eq!(
            unique(&["?column?", "?column?"]),
            ["?column?", "?column?_2"]
        );
    }

    #[test]
    fn only_sql_that_can_open_a_transaction_is_checked() {
        assert!(may_open_transaction("BEGIN; UPDATE t SET a = 1"));
        assert!(may_open_transaction("start transaction"));
        assert!(!may_open_transaction("SELECT * FROM t"));
        assert!(!may_open_transaction("COMMIT"));
    }
}

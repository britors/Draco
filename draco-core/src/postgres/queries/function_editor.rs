use serde::Serialize;

use super::helpers::*;
use crate::error::Result;
use crate::postgres::cursor::QueryCursor;
use crate::postgres::notices::ServerNotice;
use crate::postgres::pool::{type_label, PostgresDriver, ScriptResult, TextQueryResult};
use tokio::sync::watch;

#[derive(Debug, Clone, Serialize)]
pub struct FunctionOverload {
    pub ddl: String,
    pub args: String,
    pub oid: String,
}

pub async fn get_function_ddl(
    driver: &PostgresDriver,
    schema: &str,
    func_name: &str,
) -> Result<Vec<FunctionOverload>> {
    let rows = driver
        .query(
            "SELECT pg_get_functiondef(p.oid) AS ddl, pg_get_function_identity_arguments(p.oid) AS args, p.oid::text AS oid \
             FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = $1 AND p.proname = $2 ORDER BY p.oid",
            &[&schema, &func_name],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|r| FunctionOverload {
            ddl: get_str(r, "ddl"),
            args: get_str(r, "args"),
            oid: get_str(r, "oid"),
        })
        .collect())
}

pub async fn save_function(driver: &PostgresDriver, ddl: &str) -> Result<()> {
    driver.query(ddl, &[]).await?;
    Ok(())
}

pub async fn validate_function(driver: &PostgresDriver, ddl: &str) -> Result<Option<String>> {
    driver.query("BEGIN", &[]).await?;
    let result = driver.query(ddl, &[]).await;
    driver.query("ROLLBACK", &[]).await.ok();
    match result {
        Ok(_) => Ok(None),
        Err(err) => Ok(Some(err.to_string())),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionTestResult {
    pub columns: Vec<String>,
    pub rows: Vec<serde_json::Map<String, serde_json::Value>>,
    /// Rows the statement returned; more than `rows.len()` when the result was cut.
    pub total_rows: u64,
    /// The SQL left a transaction open, so its changes were rolled back.
    pub rolled_back: bool,
    /// Type of each column, empty when the protocol does not tell (scripts and routines).
    pub column_types: Vec<String>,
    pub notices: Vec<ServerNotice>,
}

pub async fn call_function(driver: &PostgresDriver, sql: &str) -> Result<FunctionTestResult> {
    execute_query(driver, sql).await
}

fn validate_type_list(value: &str) -> Result<()> {
    if value.len() > 500
        || value.contains('\0')
        || value.contains(';')
        || value.contains("--")
        || value.contains("/*")
        || value.contains("*/")
        || value.chars().any(char::is_control)
    {
        return Err(crate::error::CoreError::Other(
            "Argument type list is invalid".to_string(),
        ));
    }
    Ok(())
}

/// Looks up the extension (if any) that owns `schema.name(identity_arguments)` via `pg_depend`'s
/// `'e'` (extension member) dependency — the same relationship `\dx+` reports. A hit means the
/// object was installed by `CREATE EXTENSION`, not authored by a user, and must not be dropped
/// directly (PostgreSQL itself would refuse without `CASCADE`, but we want a clear message
/// instead of a raw driver error, and to keep the UI from offering the action at all).
async fn extension_owning_routine(
    driver: &PostgresDriver,
    schema: &str,
    name: &str,
    identity_arguments: &str,
) -> Result<Option<String>> {
    let qualified = format!(
        "{}.{}({})",
        quote_ident(schema),
        quote_ident(name),
        identity_arguments
    );
    // `to_regprocedure($1)` rather than `$1::regprocedure`: a direct cast on the parameter makes
    // Postgres infer $1's type as `regprocedure` (an OID type) itself, which tokio-postgres can't
    // encode a Rust `String` into ("error serializing parameter 0"). Calling the function instead
    // resolves $1 to its declared `text` argument type, which `String` serializes fine as.
    let rows = driver
        .query(
            "SELECT e.extname FROM pg_depend d \
             JOIN pg_extension e ON e.oid = d.refobjid \
             WHERE d.classid = 'pg_proc'::regclass AND d.deptype = 'e' AND d.objid = to_regprocedure($1)",
            &[&qualified],
        )
        .await?;
    Ok(rows.first().map(|r| get_str(r, "extname")))
}

/// Drops a function or procedure. `identity_arguments` is the exact parameter type list
/// PostgreSQL itself reports via `pg_get_function_identity_arguments` (e.g. `"integer, text"`)
/// — required so DROP resolves the right overload instead of every overload sharing the name.
pub async fn drop_routine(
    driver: &PostgresDriver,
    schema: &str,
    name: &str,
    identity_arguments: &str,
    is_procedure: bool,
) -> Result<()> {
    validate_type_list(identity_arguments)?;
    let kind = if is_procedure {
        "PROCEDURE"
    } else {
        "FUNCTION"
    };
    if let Some(extname) =
        extension_owning_routine(driver, schema, name, identity_arguments).await?
    {
        return Err(crate::error::CoreError::Other(format!(
            "\"{name}\" was installed by the \"{extname}\" extension and can't be dropped directly. Drop or alter the extension instead."
        )));
    }
    let qualified = format!("{}.{}", quote_ident(schema), quote_ident(name));
    let sql = format!("DROP {kind} {qualified}({identity_arguments})");
    driver.query(&sql, &[]).await?;
    Ok(())
}

/// Runs an existing function/procedure with caller-supplied arguments. Each argument is sent as
/// an untyped SQL string literal (`E'...'` with every backslash and quote escaped, `NULL` for a
/// missing value), exactly what a `psql` user would type: PostgreSQL resolves the literal
/// against the routine's declared parameter types and overloads, so an `integer` or `numeric`
/// parameter accepts `"42"` or `"1.5"`. Binding the values as `$N` parameters does not work
/// here — the binary protocol can only bind a `String` to text-like parameters, and its result
/// rows decode `numeric`, timestamps, `uuid`, `json` and arrays as NULL — so the call goes
/// through the same text path as `execute_query`. A value like `1); DROP TABLE x; --` is still
/// just a literal text argument, not executable SQL.
///
/// `params` covers only the IN/INOUT/VARIADIC positions in call order — OUT-only parameters
/// aren't passed by the caller in PostgreSQL's own call syntax, so the UI must already have
/// filtered those out.
pub async fn call_routine(
    driver: &PostgresDriver,
    schema: &str,
    name: &str,
    is_procedure: bool,
    params: &[Option<String>],
) -> Result<FunctionTestResult> {
    let arguments: Vec<String> = params
        .iter()
        .map(|value| match value {
            Some(text) => quote_literal(text),
            None => "NULL".to_string(),
        })
        .collect();
    let qualified = format!("{}.{}", quote_ident(schema), quote_ident(name));
    let sql = if is_procedure {
        format!("CALL {}({})", qualified, arguments.join(", "))
    } else {
        format!("SELECT * FROM {}({})", qualified, arguments.join(", "))
    };
    execute_query(driver, &sql).await
}

/// Result shape shared by the SQL query editor and the function tester — same "run arbitrary
/// SQL, get columns + rows back" operation either way.
pub type QueryResult = FunctionTestResult;

pub async fn execute_query(driver: &PostgresDriver, sql: &str) -> Result<QueryResult> {
    Ok(text_query_result(driver.query_text(sql).await?))
}

/// Runs one query that cannot write and returns at most `limit` rows.
pub async fn execute_read_only_query(
    driver: &PostgresDriver,
    sql: &str,
    limit: usize,
) -> Result<QueryResult> {
    Ok(text_query_result(
        driver.query_text_read_only(sql, limit).await?,
    ))
}

pub async fn execute_query_cancelable(
    driver: &PostgresDriver,
    sql: &str,
    cancel_rx: watch::Receiver<bool>,
) -> Result<QueryResult> {
    Ok(text_query_result(
        driver.query_text_cancelable(sql, cancel_rx).await?,
    ))
}

/// Opens a query as a cursor and reads its first `limit` rows; see `PostgresDriver::open_cursor`.
pub async fn open_result(
    driver: &PostgresDriver,
    sql: &str,
    limit: usize,
    cancel_rx: watch::Receiver<bool>,
) -> Result<Option<(QueryResult, Option<QueryCursor>)>> {
    Ok(driver
        .open_cursor(sql, limit, cancel_rx)
        .await?
        .map(|(first, cursor)| (text_query_result(first), cursor)))
}

/// The next rows of an open result.
pub async fn fetch_result(
    cursor: &mut QueryCursor,
    limit: usize,
) -> Result<Vec<serde_json::Map<String, serde_json::Value>>> {
    let rows = cursor.fetch(limit).await?;
    Ok(rows
        .iter()
        .map(|row| text_row_to_json_map(&cursor.columns, row))
        .collect())
}

fn text_query_result(result: TextQueryResult) -> QueryResult {
    QueryResult {
        columns: result
            .columns
            .iter()
            .map(|(name, _)| name.clone())
            .collect(),
        rows: result
            .rows
            .iter()
            .map(|row| text_row_to_json_map(&result.columns, row))
            .collect(),
        total_rows: result.total_rows,
        rolled_back: result.rolled_back,
        column_types: result
            .columns
            .iter()
            .map(|(_, kind)| type_label(kind))
            .collect(),
        notices: result.notices,
    }
}

/// Runs `sql` as a multi-statement script via the simple query protocol (`simple_query`,
/// the row-preserving sibling of `batch_execute` — already used by `alter_table` for the
/// side-effect-only case) instead of `execute_query`'s single prepared statement — lets the
/// editor's "Run as script" button execute a buffer with several `;`-separated statements,
/// which `execute_query` would reject.
///
/// Only the *last* statement's outcome is returned (a single grid can't show one shape per
/// statement): its rows if it produced any (e.g. a trailing `SELECT`/`RETURNING`), otherwise a
/// synthetic one-row `rows_affected` result so a plain `UPDATE`/`INSERT`/DDL command still
/// surfaces something instead of leaving the grid looking like nothing happened.
pub async fn execute_script(driver: &PostgresDriver, sql: &str) -> Result<QueryResult> {
    Ok(script_query_result(driver.simple_query(sql).await?))
}

pub async fn execute_script_cancelable(
    driver: &PostgresDriver,
    sql: &str,
    cancel_rx: watch::Receiver<bool>,
) -> Result<QueryResult> {
    Ok(script_query_result(
        driver.simple_query_cancelable(sql, cancel_rx).await?,
    ))
}

fn script_query_result(script: ScriptResult) -> QueryResult {
    // A statement without rows, or whose rows have no columns, reports the affected count.
    let columns = script.columns.unwrap_or_default();
    if columns.is_empty() {
        let mut map = serde_json::Map::new();
        map.insert(
            "rows_affected".to_string(),
            serde_json::Value::from(script.affected),
        );
        return QueryResult {
            columns: vec!["rows_affected".to_string()],
            rows: vec![map],
            total_rows: 1,
            rolled_back: script.rolled_back,
            column_types: Vec::new(),
            notices: script.notices,
        };
    }
    let rows = script
        .rows
        .into_iter()
        .map(|row| {
            columns
                .iter()
                .cloned()
                .zip(row.into_iter().map(serde_json::Value::from))
                .collect()
        })
        .collect();
    QueryResult {
        columns,
        rows,
        total_rows: script.total_rows,
        rolled_back: script.rolled_back,
        column_types: Vec::new(),
        notices: script.notices,
    }
}

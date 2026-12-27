//! Reads the result of one query in pages, so a large result shows its first rows right away.
//!
//! The query runs once, in a cursor inside a `READ ONLY` transaction: no page repeats or skips a
//! row, whatever the query's order. The transaction keeps a session of the pool while it is open,
//! so its owner must close it when the result is replaced or stays idle.

use deadpool_postgres::Object;
use tokio::sync::watch;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::Type;

use crate::error::{CoreError, Result};
use crate::postgres::pool::{text_query, PostgresDriver, TextQueryResult};

/// An open cursor. Dropping it closes its session; `close` returns the session to the pool.
pub struct QueryCursor {
    client: Option<Object>,
    pub(crate) columns: Vec<(String, Type)>,
}

impl QueryCursor {
    /// The next rows, fewer than `limit` only at the end of the result.
    pub async fn fetch(&mut self, limit: usize) -> Result<Vec<Vec<Option<String>>>> {
        let client = self.client.as_ref().ok_or(CoreError::NotConnected)?;
        Ok(text_query(client, &fetch_sql(limit)).await?.rows)
    }

    pub async fn close(mut self) {
        if let Some(client) = self.client.take() {
            roll_back(client).await;
        }
    }
}

impl Drop for QueryCursor {
    fn drop(&mut self) {
        // Its transaction is still open, so the session cannot go back to the pool.
        if let Some(client) = self.client.take() {
            drop(Object::take(client));
        }
    }
}

async fn roll_back(client: Object) {
    if client.batch_execute("ROLLBACK").await.is_err() {
        drop(Object::take(client));
    }
}

fn fetch_sql(limit: usize) -> String {
    format!("FETCH FORWARD {limit} FROM draco_result")
}

/// The first word of `sql`, after comments and opening parentheses.
fn first_word(sql: &str) -> String {
    let mut rest = sql;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
        if let Some(comment) = rest.strip_prefix("--") {
            rest = comment.split_once('\n').map_or("", |(_, after)| after);
        } else if rest.starts_with("/*") {
            let mut depth = 0;
            let mut end = rest.len();
            let bytes = rest.as_bytes();
            let mut index = 0;
            while index + 1 < bytes.len() {
                match &bytes[index..index + 2] {
                    b"/*" => depth += 1,
                    b"*/" => depth -= 1,
                    _ => {
                        index += 1;
                        continue;
                    }
                }
                index += 2;
                if depth == 0 {
                    end = index;
                    break;
                }
            }
            rest = &rest[end..];
        } else {
            return rest
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .collect::<String>()
                .to_ascii_lowercase();
        }
    }
}

/// Every name followed by `(`, as PostgreSQL would fold it. Text inside strings and comments may
/// add names that are not calls, which only makes the caller more careful.
fn called_names(sql: &str) -> Vec<String> {
    let mut names = Vec::new();
    for (position, _) in sql.match_indices('(') {
        let before = sql[..position].trim_end();
        let name = if let Some(quoted) = before.strip_suffix('"') {
            quoted
                .rfind('"')
                .map(|start| quoted[start + 1..].to_string())
        } else {
            let start = before
                .char_indices()
                .rev()
                .take_while(|(_, c)| c.is_alphanumeric() || *c == '_' || *c == '$')
                .last()
                .map(|(index, _)| index);
            start.map(|index| before[index..].to_lowercase())
        };
        names.extend(name.filter(|name| !name.is_empty()));
    }
    names.sort();
    names.dedup();
    names
}

impl PostgresDriver {
    /// Opens `sql` as a cursor and reads its first `limit` rows. The cursor comes back only when
    /// there may be more. `None` means that the statement has to run as a whole, and that nothing
    /// of it has run: it is not a plain query, it writes, or it calls a volatile function, whose
    /// effects must not depend on how far the user scrolls.
    pub async fn open_cursor(
        &self,
        sql: &str,
        limit: usize,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<Option<(TextQueryResult, Option<QueryCursor>)>> {
        if !matches!(
            first_word(sql).as_str(),
            "select" | "with" | "values" | "table"
        ) {
            return Ok(None);
        }
        let client = self.client().await?;
        let names = called_names(sql);
        if !names.is_empty() {
            let volatile: bool = client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_proc \
                     WHERE provolatile = 'v' AND proname::text = ANY($1))",
                    &[&names],
                )
                .await?
                .get(0);
            if volatile {
                return Ok(None);
            }
        }
        let listening = self.notices().listen(&client).await;
        // From here on, dropping the cursor (as when this future is dropped) closes the session.
        let mut cursor = QueryCursor {
            client: Some(client),
            columns: Vec::new(),
        };
        let client = cursor.client.as_ref().expect("just set");
        client.batch_execute("BEGIN READ ONLY").await?;
        // Declaring only plans the query. Whatever is refused here runs, or fails with its own
        // message and position, the usual way.
        let declare = format!("DECLARE draco_result NO SCROLL CURSOR FOR {sql}");
        if client.execute(&declare, &[]).await.is_err() {
            cursor.close().await;
            return Ok(None);
        }
        let first = self
            .cancelable(
                client.cancel_token(),
                text_query(client, &fetch_sql(limit)),
                cancel_rx,
            )
            .await;
        let mut first = match first {
            Ok(first) => first,
            Err(error) => {
                cursor.close().await;
                // The read-only transaction undid everything, so running it again is safe.
                return match &error {
                    CoreError::Postgres(cause)
                        if cause.code() == Some(&SqlState::READ_ONLY_SQL_TRANSACTION) =>
                    {
                        Ok(None)
                    }
                    _ => Err(error),
                };
            }
        };
        first.notices = listening.take();
        if first.rows.len() < limit {
            cursor.close().await;
            return Ok(Some((first, None)));
        }
        cursor.columns.clone_from(&first.columns);
        Ok(Some((first, Some(cursor))))
    }

    /// How many rows a query returns, counted by the server in its own read-only transaction.
    pub async fn count_rows(&self, sql: &str, cancel_rx: watch::Receiver<bool>) -> Result<i64> {
        let mut client = self.client().await?;
        let cancel_token = client.cancel_token();
        let transaction = client.build_transaction().read_only(true).start().await?;
        let sql = sql.trim_end_matches(|c: char| c.is_whitespace() || c == ';');
        let count = format!("SELECT pg_catalog.count(*) FROM ({sql}\n) AS draco_count");
        let row = self
            .cancelable(cancel_token, transaction.query_one(&count, &[]), cancel_rx)
            .await?;
        transaction.rollback().await?;
        Ok(row.get(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_word_skips_comments_and_parentheses() {
        assert_eq!(first_word("SELECT 1"), "select");
        assert_eq!(
            first_word("-- note\n /* a /* b */ c */ ((Select 1))"),
            "select"
        );
        assert_eq!(first_word("/* open"), "");
        assert_eq!(first_word("-- only a comment"), "");
        assert_eq!(first_word("EXPLAIN SELECT 1"), "explain");
    }

    #[test]
    fn called_names_follow_identifier_folding() {
        assert_eq!(
            called_names(r#"SELECT Now (), public."DoIt"(1), (2) FROM t WHERE a IN (ação_1(3))"#),
            ["DoIt", "ação_1", "in", "now"]
        );
        assert!(called_names(r#"select * from public."CompanyUser""#).is_empty());
    }
}

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{CoreError, Result};
use crate::postgres::pool::PostgresDriver;

use super::helpers::*;

#[derive(Debug, Clone, Serialize)]
pub struct BrowseResult {
    pub columns: Vec<String>,
    /// Each cell is an exact JSON value encoded as text. Keeping the encoding intact avoids
    /// losing `bigint`/`numeric` precision when the result crosses a JavaScript IPC boundary.
    pub rows: Vec<BTreeMap<String, String>>,
    pub total: i64,
    /// PostgreSQL type of each entry in `columns`.
    pub column_types: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseSort {
    pub column: String,
    #[serde(default)]
    pub descending: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowseOperator {
    Equals,
    Contains,
    GreaterThan,
    LessThan,
    IsNull,
    IsNotNull,
}

/// One condition on one column; several are combined with `AND`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseFilter {
    pub column: String,
    pub operator: BrowseOperator,
    /// Text as typed by the user, converted by PostgreSQL to the column's type. Ignored by the
    /// null checks.
    #[serde(default)]
    pub value: String,
}

struct BrowseColumn {
    name: String,
    display_type: String,
    /// Type without its modifier: casting a filter to `varchar(5)` would cut it silently.
    cast_type: String,
}

/// Builds the `WHERE` clause and its text parameters, the first of which is `$first_index`.
fn browse_predicate(
    filters: &[BrowseFilter],
    columns: &[BrowseColumn],
    first_index: usize,
) -> Result<(String, Vec<String>)> {
    let mut conditions = Vec::new();
    let mut params = Vec::new();
    for filter in filters {
        let column = columns
            .iter()
            .find(|column| column.name == filter.column)
            .ok_or_else(|| CoreError::Other(format!("unknown column: {}", filter.column)))?;
        let name = format!("source.{}", quote_ident(&column.name));
        let index = first_index + params.len();
        let typed =
            |operator: &str| format!("{name} {operator} ${index}::text::{}", column.cast_type);
        let condition = match filter.operator {
            BrowseOperator::IsNull => format!("{name} IS NULL"),
            BrowseOperator::IsNotNull => format!("{name} IS NOT NULL"),
            BrowseOperator::Equals => typed("="),
            BrowseOperator::GreaterThan => typed(">"),
            BrowseOperator::LessThan => typed("<"),
            BrowseOperator::Contains => {
                format!("strpos(lower({name}::text), lower(${index}::text)) > 0")
            }
        };
        if !matches!(
            filter.operator,
            BrowseOperator::IsNull | BrowseOperator::IsNotNull
        ) {
            params.push(filter.value.clone());
        }
        conditions.push(condition);
    }
    let clause = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };
    Ok((clause, params))
}

/// Orders by the chosen column and then by something unique, so that a row never shows up on two
/// pages: the key when there is one, otherwise the row's physical position (tables only).
fn browse_order(sort: Option<&BrowseSort>, keys: &[String], has_row_position: bool) -> String {
    let mut terms = Vec::new();
    if let Some(sort) = sort {
        let direction = if sort.descending { " DESC" } else { "" };
        terms.push(format!("source.{}{direction}", quote_ident(&sort.column)));
    }
    if keys.is_empty() {
        if has_row_position {
            terms.push("source.tableoid, source.ctid".to_string());
        }
    } else {
        terms.extend(
            keys.iter()
                .filter(|key| sort.is_none_or(|sort| &sort.column != *key))
                .map(|key| format!("source.{}", quote_ident(key))),
        );
    }
    if terms.is_empty() {
        String::new()
    } else {
        format!(" ORDER BY {}", terms.join(", "))
    }
}

pub async fn browse_table_data(
    driver: &PostgresDriver,
    schema: &str,
    table: &str,
    offset: i64,
    limit: i64,
) -> Result<BrowseResult> {
    browse_table_page(driver, schema, table, offset, limit, &[], None, &[]).await
}

#[allow(clippy::too_many_arguments)]
pub async fn browse_table_page(
    driver: &PostgresDriver,
    schema: &str,
    table: &str,
    offset: i64,
    limit: i64,
    keys: &[String],
    sort: Option<&BrowseSort>,
    filters: &[BrowseFilter],
) -> Result<BrowseResult> {
    let q_schema = quote_ident(schema);
    let q_table = quote_ident(table);
    let column_rows = driver
        .query(
            "SELECT a.attname::text AS name, format_type(a.atttypid, a.atttypmod) AS display_type, \
                    format_type(a.atttypid, -1) AS cast_type, \
                    c.relkind IN ('r', 'm', 'p') AS has_row_position \
             FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY a.attnum",
            &[&schema, &table],
        )
        .await?;
    let columns: Vec<BrowseColumn> = column_rows
        .iter()
        .map(|row| BrowseColumn {
            name: get_str(row, "name"),
            display_type: get_str(row, "display_type"),
            cast_type: get_str(row, "cast_type"),
        })
        .collect();
    let has_row_position = column_rows
        .first()
        .and_then(|row| row.try_get::<_, bool>("has_row_position").ok())
        .unwrap_or(false);
    if let Some(sort) = sort {
        if !columns.iter().any(|column| column.name == sort.column) {
            return Err(CoreError::Other(format!("unknown column: {}", sort.column)));
        }
    }
    let (count_where, filter_values) = browse_predicate(filters, &columns, 1)?;
    let filter_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = filter_values
        .iter()
        .map(|value| value as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    let count_rows = driver
        .query(
            &format!("SELECT COUNT(*) AS count FROM {q_schema}.{q_table} AS source{count_where}"),
            &filter_params,
        )
        .await?;
    let (page_where, _) = browse_predicate(filters, &columns, 3)?;
    let order_clause = browse_order(sort, keys, has_row_position);
    let mut page_params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&limit, &offset];
    page_params.extend(&filter_params);
    let rows = driver
        .query(
            &format!(
                "SELECT (SELECT jsonb_object_agg(cell.key, cell.value::text) \
                         FROM jsonb_each(to_jsonb(source)) AS cell) AS data \
                 FROM {q_schema}.{q_table} AS source{page_where}{order_clause} LIMIT $1 OFFSET $2"
            ),
            &page_params,
        )
        .await?;
    Ok(BrowseResult {
        column_types: columns
            .iter()
            .map(|column| column.display_type.clone())
            .collect(),
        columns: columns.into_iter().map(|column| column.name).collect(),
        rows: rows
            .iter()
            .filter_map(|row| row.try_get::<_, Value>("data").ok())
            .filter_map(|value| value.as_object().cloned())
            .map(|row| {
                row.into_iter()
                    .filter_map(|(column, value)| {
                        value.as_str().map(|value| (column, value.to_string()))
                    })
                    .collect()
            })
            .collect(),
        total: count_rows.first().map(|r| get_i64(r, "count")).unwrap_or(0),
    })
}

pub async fn update_table_row_json(
    driver: &PostgresDriver,
    schema: &str,
    table: &str,
    keys: &[(String, Value)],
    column: &str,
    new_value: &Value,
) -> Result<()> {
    let q_schema = quote_ident(schema);
    let q_table = quote_ident(table);
    let q_column = quote_ident(column);
    let new_value_json = serde_json::to_string(new_value)
        .map_err(|error| CoreError::Other(format!("could not encode table value: {error}")))?;
    let (where_clause, key_params) = json_key_predicate(keys, 3)?;
    let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
        vec![&column, &new_value_json];
    params.extend(
        key_params
            .iter()
            .map(|value| value as &(dyn tokio_postgres::types::ToSql + Sync)),
    );
    let rows = driver
        .query(
            &format!(
                "UPDATE {q_schema}.{q_table} AS target \
                 SET {q_column} = (jsonb_populate_record(NULL::{q_schema}.{q_table}, \
                    jsonb_build_object($1::text, $2::jsonb))).{q_column} \
                 WHERE {where_clause} RETURNING 1"
            ),
            &params,
        )
        .await?;
    ensure_single_row(rows.len(), "update")
}

pub async fn insert_table_row_json(
    driver: &PostgresDriver,
    schema: &str,
    table: &str,
    values: &[(String, Value)],
) -> Result<()> {
    let q_schema = quote_ident(schema);
    let q_table = quote_ident(table);
    let rows = if values.is_empty() {
        driver
            .query(
                &format!("INSERT INTO {q_schema}.{q_table} DEFAULT VALUES RETURNING 1"),
                &[],
            )
            .await?
    } else {
        let columns = values
            .iter()
            .map(|(column, _)| quote_ident(column))
            .collect::<Vec<_>>();
        let object = values.iter().cloned().collect::<serde_json::Map<_, _>>();
        let object_json = serde_json::to_string(&object)
            .map_err(|error| CoreError::Other(format!("could not encode table row: {error}")))?;
        driver
            .query(
                &format!(
                    "INSERT INTO {q_schema}.{q_table} ({column_list}) \
                     SELECT {column_list} FROM jsonb_populate_record(\
                        NULL::{q_schema}.{q_table}, $1::jsonb) RETURNING 1",
                    column_list = columns.join(", ")
                ),
                &[&object_json],
            )
            .await?
    };
    ensure_single_row(rows.len(), "insert")
}

pub async fn delete_table_row_json(
    driver: &PostgresDriver,
    schema: &str,
    table: &str,
    keys: &[(String, Value)],
) -> Result<()> {
    let q_schema = quote_ident(schema);
    let q_table = quote_ident(table);
    let (where_clause, key_params) = json_key_predicate(keys, 1)?;
    let params = key_params
        .iter()
        .map(|value| value as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect::<Vec<_>>();
    let rows = driver
        .query(
            &format!(
                "DELETE FROM {q_schema}.{q_table} AS target \
                 WHERE {where_clause} RETURNING 1"
            ),
            &params,
        )
        .await?;
    ensure_single_row(rows.len(), "delete")
}

fn json_key_predicate(
    keys: &[(String, Value)],
    first_parameter: usize,
) -> Result<(String, Vec<String>)> {
    if keys.is_empty() {
        return Err(CoreError::Other(
            "a primary key is required to identify the table row".to_string(),
        ));
    }
    let mut params = Vec::with_capacity(keys.len() * 2);
    let predicates = keys
        .iter()
        .enumerate()
        .map(|(index, (column, value))| {
            let parameter = first_parameter + index * 2;
            params.push(column.clone());
            params.push(serde_json::to_string(value).map_err(|error| {
                CoreError::Other(format!("could not encode primary key value: {error}"))
            })?);
            Ok(format!(
                "to_jsonb(target) -> ${parameter}::text IS NOT DISTINCT FROM ${}::jsonb",
                parameter + 1
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((predicates.join(" AND "), params))
}

fn ensure_single_row(rows: usize, operation: &str) -> Result<()> {
    match rows {
        1 => Ok(()),
        0 => Err(CoreError::Other(format!(
            "table row was not found during {operation}"
        ))),
        _ => Err(CoreError::Other(format!(
            "table row identity was not unique during {operation}"
        ))),
    }
}

pub async fn update_table_row(
    driver: &PostgresDriver,
    schema: &str,
    table: &str,
    pk_cols: &[String],
    pk_vals: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    column: &str,
    new_value: Option<&str>,
) -> Result<()> {
    let q_schema = quote_ident(schema);
    let q_table = quote_ident(table);
    let q_col = quote_ident(column);
    let where_clause = pk_cols
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{} = ${}", quote_ident(c), i + 2))
        .collect::<Vec<_>>()
        .join(" AND ");
    let new_value = new_value.filter(|v| !v.is_empty());
    let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&new_value];
    params.extend_from_slice(pk_vals);
    driver
        .query(
            &format!("UPDATE {q_schema}.{q_table} SET {q_col} = $1 WHERE {where_clause}"),
            &params,
        )
        .await?;
    Ok(())
}

pub async fn insert_table_row(
    driver: &PostgresDriver,
    schema: &str,
    table: &str,
    columns: &[String],
    values: &[Option<String>],
) -> Result<()> {
    let q_schema = quote_ident(schema);
    let q_table = quote_ident(table);
    let col_list = columns
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholders = (0..columns.len())
        .map(|i| format!("${}", i + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = values
        .iter()
        .map(|v| v as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    driver
        .query(
            &format!("INSERT INTO {q_schema}.{q_table} ({col_list}) VALUES ({placeholders})"),
            &params,
        )
        .await?;
    Ok(())
}

pub async fn delete_table_row(
    driver: &PostgresDriver,
    schema: &str,
    table: &str,
    pk_cols: &[String],
    pk_vals: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> Result<()> {
    let q_schema = quote_ident(schema);
    let q_table = quote_ident(table);
    let where_clause = pk_cols
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{} = ${}", quote_ident(c), i + 1))
        .collect::<Vec<_>>()
        .join(" AND ");
    driver
        .query(
            &format!("DELETE FROM {q_schema}.{q_table} WHERE {where_clause}"),
            pk_vals,
        )
        .await?;
    Ok(())
}

pub async fn drop_table(driver: &PostgresDriver, schema: &str, table: &str) -> Result<()> {
    driver
        .query(
            &format!("DROP TABLE {}.{}", quote_ident(schema), quote_ident(table)),
            &[],
        )
        .await?;
    Ok(())
}

pub async fn truncate_table(driver: &PostgresDriver, schema: &str, table: &str) -> Result<()> {
    driver
        .query(
            &format!(
                "TRUNCATE TABLE {}.{}",
                quote_ident(schema),
                quote_ident(table)
            ),
            &[],
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, cast_type: &str) -> BrowseColumn {
        BrowseColumn {
            name: name.into(),
            display_type: cast_type.into(),
            cast_type: cast_type.into(),
        }
    }

    fn filter(column: &str, operator: BrowseOperator, value: &str) -> BrowseFilter {
        BrowseFilter {
            column: column.into(),
            operator,
            value: value.into(),
        }
    }

    #[test]
    fn filters_send_values_as_parameters_and_quote_columns() {
        let columns = [column("id", "integer"), column("a\"b", "text")];
        let (clause, params) = browse_predicate(
            &[
                filter("a\"b", BrowseOperator::IsNotNull, "ignored"),
                filter("id", BrowseOperator::GreaterThan, "1; DROP TABLE x"),
                filter("a\"b", BrowseOperator::Contains, "50%"),
            ],
            &columns,
            3,
        )
        .unwrap();
        assert_eq!(
            clause,
            " WHERE source.\"a\"\"b\" IS NOT NULL AND source.\"id\" > $3::text::integer \
             AND strpos(lower(source.\"a\"\"b\"::text), lower($4::text)) > 0"
        );
        assert_eq!(params, ["1; DROP TABLE x", "50%"]);
        assert!(
            browse_predicate(&[filter("x", BrowseOperator::Equals, "1")], &columns, 1).is_err()
        );
        assert_eq!(browse_predicate(&[], &columns, 1).unwrap().0, "");
    }

    #[test]
    fn pages_always_end_with_a_unique_order_when_there_is_one() {
        let sort = |column: &str, descending| BrowseSort {
            column: column.into(),
            descending,
        };
        let keys = ["id".to_string()];
        assert_eq!(
            browse_order(Some(&sort("name", true)), &keys, true),
            " ORDER BY source.\"name\" DESC, source.\"id\""
        );
        assert_eq!(
            browse_order(Some(&sort("id", true)), &keys, true),
            " ORDER BY source.\"id\" DESC"
        );
        assert_eq!(
            browse_order(Some(&sort("name", false)), &[], true),
            " ORDER BY source.\"name\", source.tableoid, source.ctid"
        );
        assert_eq!(browse_order(None, &[], false), "");
    }

    #[test]
    fn json_key_predicate_uses_parameters_for_names_and_values() {
        let keys = vec![("id\" OR true --".to_string(), serde_json::json!(42))];
        let (sql, params) = json_key_predicate(&keys, 3).expect("predicate");
        assert_eq!(
            sql,
            "to_jsonb(target) -> $3::text IS NOT DISTINCT FROM $4::jsonb"
        );
        assert_eq!(params, vec!["id\" OR true --", "42"]);
        assert!(!sql.contains("OR true"));
    }

    #[test]
    fn json_key_predicate_rejects_missing_identity() {
        let error = json_key_predicate(&[], 1).expect_err("empty keys must fail");
        assert!(error.to_string().contains("primary key"));
    }
}

//! Databases of the connected server.

use crate::error::Result;
use crate::postgres::pool::PostgresDriver;

use super::helpers::get_str;

/// Databases the current role may connect to, without templates. `pg_hba.conf` can still refuse
/// one of them, which only shows when it is opened.
pub async fn get_accessible_databases(driver: &PostgresDriver) -> Result<Vec<String>> {
    let rows = driver
        .query(
            "SELECT datname::text AS name FROM pg_catalog.pg_database \
             WHERE datallowconn AND NOT datistemplate \
             AND pg_catalog.has_database_privilege(oid, 'CONNECT') \
             ORDER BY datname",
            &[],
        )
        .await?;
    Ok(rows.iter().map(|row| get_str(row, "name")).collect())
}

//! Live validation of the application boundary used by the Tauri commands.
//!
//! This test is ignored by default and never stores a password. It reads the password for the
//! source connection from Secret Service, creates a temporary metadata connection, exercises the
//! same application methods exposed by Tauri, and removes only its temporary metadata afterward.
//!
//! Every test here goes through the real XDG store, so the process points `XDG_CONFIG_HOME` at a
//! throwaway directory before touching it (the user's own connections, history and preferences
//! stay untouched) and the tests run one at a time: they would otherwise race each other's
//! load-modify-write of `connections.toml` and lose entries.

use draco_app::{
    Application, ApplicationError, ConnectionInput, CreateRoleInput, TableImportFormat,
    TableImportInput, TableImportMappingInput, TableImportSourceInput,
};
use draco_core::error::CoreError;
use draco_core::secrets;
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name} to run this test"))
}

static STORE_GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Serialises the tests of this binary and redirects the XDG config store to a directory that
/// belongs to this process only. The guard must stay alive for the whole test.
async fn isolated_store() -> tokio::sync::MutexGuard<'static, ()> {
    let guard = STORE_GUARD.lock().await;
    let dir = std::env::temp_dir().join(format!("draco-live-app-config-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temporary XDG config directory");
    std::env::set_var("XDG_CONFIG_HOME", &dir);
    guard
}

fn live_input(id: &str, label: &str, read_only: bool) -> ConnectionInput {
    ConnectionInput {
        id: Some(id.to_string()),
        label: label.to_string(),
        host: env("DRACO_TEST_HOST"),
        port: 5432,
        database: env("DRACO_TEST_DB"),
        user: env("DRACO_TEST_USER"),
        ssl: false,
        ssl_verify: false,
        ssl_ca_path: None,
        ssh_enabled: false,
        ssh_host: None,
        ssh_port: None,
        ssh_user: None,
        ssh_key_path: None,
        ssh_jump_host: None,
        ssh_jump_port: None,
        ssh_jump_user: None,
        ssh_jump_key_path: None,
        favorite: false,
        folder_id: None,
        environment: None,
        read_only,
    }
}

/// SQLSTATE 25006, raised by PostgreSQL itself (the message text depends on the server locale).
fn is_read_only_transaction_error(error: &ApplicationError) -> bool {
    matches!(
        error,
        ApplicationError::Core(CoreError::Postgres(error))
            if error.code().map(|state| state.code()) == Some("25006")
    )
}

#[tokio::test]
#[ignore]
async fn read_only_connection_is_refused_writes_by_the_server() {
    let _store = isolated_store().await;
    let source_id = env("DRACO_TEST_CONN_ID");
    let password = secrets::get_password(&source_id)
        .await
        .expect("source password available in Secret Service");
    let writer = format!("draco-tauri-live-writer-{}", std::process::id());
    let reader = format!("draco-tauri-live-reader-{}", std::process::id());
    let schema = format!("draco_live_ro_{}", std::process::id());

    let app = Application::new();
    let scenario = AssertUnwindSafe(async {
        app.save_connection(live_input(&writer, "Read-only live writer", false))
            .await
            .expect("save writer metadata");
        app.save_connection(live_input(&reader, "Read-only live reader", true))
            .await
            .expect("save reader metadata");
        app.connect(&writer, &password, 30_000, None, None)
            .await
            .expect("connect writer");
        app.connect(&reader, &password, 30_000, None, None)
            .await
            .expect("connect read-only reader");
        app.execute_script(
            &writer,
            &format!(
                "CREATE SCHEMA {schema}; CREATE TABLE {schema}.items (id integer PRIMARY KEY); \
                 INSERT INTO {schema}.items VALUES (1)"
            ),
        )
        .await
        .expect("writer creates the fixture");

        let rows = app
            .execute_query(
                &reader,
                &format!("SELECT count(*) AS total FROM {schema}.items"),
            )
            .await
            .expect("read-only connection still reads");
        assert_eq!(rows.rows.len(), 1);

        for sql in [
            format!("INSERT INTO {schema}.items VALUES (2)"),
            format!("UPDATE {schema}.items SET id = 3"),
            format!("DELETE FROM {schema}.items"),
            format!("CREATE TABLE {schema}.other (id integer)"),
            format!("DROP TABLE {schema}.items"),
        ] {
            let error = app
                .execute_query(&reader, &sql)
                .await
                .expect_err("PostgreSQL must refuse a write on a read-only connection");
            assert!(is_read_only_transaction_error(&error), "{sql}: {error}");
        }
        let error = app
            .execute_script(&reader, &format!("TRUNCATE {schema}.items"))
            .await
            .expect_err("scripts are refused too");
        assert!(is_read_only_transaction_error(&error), "{error}");

        // Draco refuses its own write operations and attempts to undo the session setting.
        assert!(matches!(
            app.execute_query(&reader, "SET default_transaction_read_only = off")
                .await,
            Err(ApplicationError::ReadOnly(_))
        ));
        assert!(matches!(
            app.create_schema(&reader, "draco_live_ro_never").await,
            Err(ApplicationError::ReadOnly(_))
        ));

        let survivors = app
            .execute_query(&writer, &format!("SELECT id FROM {schema}.items"))
            .await
            .expect("writer reads the fixture back");
        assert_eq!(
            survivors.rows.len(),
            1,
            "no write went through the read-only connection"
        );
    })
    .catch_unwind()
    .await;

    let cleanup = app
        .execute_query(&writer, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await;
    let _ = app.disconnect(&reader).await;
    let _ = app.disconnect(&writer).await;
    let removed_reader = app.delete_connection(&reader).await;
    let removed_writer = app.delete_connection(&writer).await;
    match scenario {
        Ok(()) => {
            cleanup.expect("drop the read-only fixture");
            removed_reader.expect("remove reader metadata");
            removed_writer.expect("remove writer metadata");
        }
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

#[tokio::test]
#[ignore]
async fn application_boundary_reaches_postgres_for_tauri_views() {
    let _store = isolated_store().await;
    let source_id = env("DRACO_TEST_CONN_ID");
    let password = secrets::get_password(&source_id)
        .await
        .expect("source password available in Secret Service");
    let id = format!("draco-tauri-live-{}", std::process::id());
    let input = live_input(&id, "Tauri live test", false);

    let app = Application::new();
    let scenario = AssertUnwindSafe(async {
        app.save_connection(input)
            .await
            .expect("save temporary connection metadata");
        let rejected = app
            .connect(&id, "draco-invalid-password", 3_000, None, None)
            .await;
        assert!(
            rejected.is_err(),
            "invalid credentials unexpectedly connected through application boundary"
        );
        app.connect(&id, &password, 30_000, None, None)
            .await
            .expect("recover from invalid credentials through application boundary");

        let schemas = app.list_schemas(&id).await.expect("list schemas");
        assert!(schemas.iter().any(|schema| schema.name == "public"));
        let tables = app.list_tables(&id, "public").await.expect("list tables");
        if let Some(table) = tables.first() {
            let detail = app
                .table_detail(&id, "public", &table.name)
                .await
                .expect("load full table detail");
            assert!(detail.ddl.starts_with("CREATE TABLE"));
            assert!(detail.column_stats.is_array());
        }
        let _ = app
            .list_schema_objects(&id, "public")
            .await
            .expect("list functions, sequences and triggers");
        let dashboard = app.dashboard(&id).await.expect("load dashboard");
        assert!(!dashboard.dashboard.is_null());
        let before = app.dashboard_activity(&id).await.expect("sample activity");
        assert!(before.max_conn > 0 && before.server_conn >= 1);
        assert!(before.active_conn >= 1, "the sampling session is active");
        let after = app.dashboard_activity(&id).await.expect("sample again");
        assert!(after.commits >= before.commits);
        let result = app
            .execute_query(&id, "SELECT 1 AS one")
            .await
            .expect("execute query through application boundary");
        assert_eq!(result.rows.len(), 1);
        let explain = app
            .execute_explain(&id, "SELECT 1")
            .await
            .expect("execute planning-only EXPLAIN through application boundary");
        assert_eq!(explain.columns, vec!["QUERY PLAN"]);
        assert!(!explain.rows[0]["QUERY PLAN"].is_null());

        let long_query = app.execute_query_with_operation(
            &id,
            "draco-live-cancel-activity",
            "SELECT pg_sleep(10) /* draco_live_cancel_activity */",
        );
        let cancel_from_admin = async {
            let mut target_pid = None;
            for _ in 0..40 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let admin = app.admin(&id).await.expect("poll activity for long query");
                target_pid = admin.activity.as_array().and_then(|rows| {
                    rows.iter().find_map(|row| {
                        let query = row["query"].as_str()?;
                        if !query.contains("draco_live_cancel_activity") {
                            return None;
                        }
                        row["pid"].as_i64().and_then(|pid| i32::try_from(pid).ok())
                    })
                });
                if target_pid.is_some() {
                    break;
                }
            }
            let pid = target_pid.expect("long query should appear in pg_stat_activity");
            app.cancel_activity(&id, pid)
                .await
                .expect("cancel active query through application boundary");
        };
        let (long_query_result, ()) = tokio::join!(long_query, cancel_from_admin);
        assert!(
            long_query_result.is_err(),
            "cancelled query must return an error"
        );
        let recovery = app
            .execute_query(&id, "SELECT 2 AS recovered")
            .await
            .expect("connection remains usable after activity cancellation");
        assert_eq!(recovery.rows[0]["recovered"].as_i64(), Some(2));

        app.disconnect(&id)
            .await
            .expect("disconnect through application boundary");
        assert!(
            app.execute_query(&id, "SELECT 3 AS disconnected")
                .await
                .is_err(),
            "database operation unexpectedly succeeded while disconnected"
        );
        app.connect(&id, &password, 30_000, None, None)
            .await
            .expect("reconnect after connection loss through application boundary");
        let reconnected = app
            .execute_query(&id, "SELECT 4 AS reconnected")
            .await
            .expect("query succeeds after reconnecting");
        assert_eq!(reconnected.rows[0]["reconnected"].as_i64(), Some(4));

        let _ = app.admin(&id).await.expect("load administration");
        let cron = app
            .list_cron_jobs(&id)
            .await
            .expect("detect pg_cron through application boundary");
        if !cron.installed {
            assert!(cron.jobs.is_empty());
        }
        let extensions = app
            .list_extensions(&id)
            .await
            .expect("list extensions through application boundary");
        assert!(!extensions.available.is_empty());
        let query_stats = app
            .query_stats(&id)
            .await
            .expect("load query stats through application boundary");
        if !query_stats.installed {
            assert!(query_stats.queries.is_empty());
        }
        let roles = app.list_roles(&id).await.expect("list PostgreSQL roles");
        assert!(!roles.is_empty());

        let privilege = app
            .execute_query(
                &id,
                "SELECT rolsuper FROM pg_roles WHERE rolname = current_user",
            )
            .await
            .expect("inspect current role privilege");
        if privilege.rows[0]["rolsuper"].as_bool() == Some(true) {
            let role_name = format!(
                "draco_live_role_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock after epoch")
                    .as_millis()
            );
            app.create_role(
                &id,
                CreateRoleInput {
                    name: role_name.clone(),
                    login: false,
                    create_database: false,
                    create_role: false,
                    superuser: false,
                    connection_limit: 2,
                    valid_until: None,
                },
            )
            .await
            .expect("create temporary role through application boundary");
            let listed = app.list_roles(&id).await;
            let cleanup = app.delete_role(&id, &role_name).await;
            let listed = listed.expect("reload roles after creation");
            cleanup.expect("delete temporary role through application boundary");
            assert!(listed.iter().any(|role| {
                role.name == role_name && !role.login && role.connection_limit == 2
            }));
        }
    })
    .catch_unwind()
    .await;

    // The temporary metadata and connection must be removed on both success and assertion
    // failure. `disconnect` is best-effort because connect may have failed.
    let _ = app.disconnect(&id).await;
    let cleanup = app.delete_connection(&id).await;
    match scenario {
        Ok(()) => cleanup.expect("remove temporary metadata"),
        Err(payload) => {
            if cleanup.is_err() {
                eprintln!("application live-test cleanup failed");
            }
            std::panic::resume_unwind(payload);
        }
    }
}

async fn count_rows(app: &Application, id: &str, schema: &str) -> i64 {
    let result = app
        .execute_query(
            id,
            &format!("SELECT count(*)::int AS n FROM {schema}.items"),
        )
        .await
        .expect("count rows");
    result.rows[0]["n"].as_i64().expect("count is a number")
}

#[tokio::test]
#[ignore]
async fn table_import_is_transactional() {
    let _store = isolated_store().await;
    let source_id = env("DRACO_TEST_CONN_ID");
    let password = secrets::get_password(&source_id)
        .await
        .expect("source password available in Secret Service");
    let id = format!("draco-tauri-live-import-{}", std::process::id());
    let schema = format!("draco_live_import_{}", std::process::id());
    let dir = std::env::temp_dir().join(format!("draco-live-import-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temporary directory");
    let good = dir.join("good.csv");
    let bad = dir.join("bad.csv");
    let json = dir.join("rows.json");
    std::fs::write(
        &good,
        "Name,Qty,Note\n\"Ann, A\",1,\"multi\nline\"\nBob,2,\n",
    )
    .unwrap();
    std::fs::write(&bad, "Name,Qty\nCarol,3\nDave,not-a-number\n").unwrap();
    std::fs::write(&json, r#"[{"qty": 4, "name": "Eve", "note": {"k": "v"}}]"#).unwrap();

    let app = Application::new();
    let scenario = AssertUnwindSafe(async {
        app.save_connection(live_input(&id, "Import live", false))
            .await
            .expect("save metadata");
        app.connect(&id, &password, 30_000, None, None)
            .await
            .expect("connect");
        app.execute_script(
            &id,
            &format!(
                "CREATE SCHEMA {schema}; CREATE TABLE {schema}.items (\
                   id integer GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, \
                   name text NOT NULL, qty integer NOT NULL, note text, \
                   doubled integer GENERATED ALWAYS AS (qty * 2) STORED)"
            ),
        )
        .await
        .expect("create fixture");
        let source = |path: &std::path::Path, format| TableImportSourceInput {
            path: path.to_string_lossy().into_owned(),
            format,
            delimiter: None,
            has_header: true,
            empty_as_null: true,
        };

        let file = app
            .authorize_import_file(&good.to_string_lossy())
            .await
            .expect("authorize good file");
        assert_eq!(file.format, TableImportFormat::Csv);
        let preview = app
            .preview_table_import(&id, &schema, "items", source(&good, TableImportFormat::Csv))
            .await
            .expect("preview");
        assert_eq!(preview.total_rows, 2);
        assert_eq!(
            preview.suggested_mapping,
            vec![
                Some("name".to_string()),
                Some("qty".to_string()),
                Some("note".to_string())
            ]
        );
        assert!(
            !preview
                .table_columns
                .iter()
                .any(|column| column.name == "doubled"),
            "generated columns are not import targets"
        );
        let mapping = vec![
            TableImportMappingInput {
                source_column: 0,
                table_column: "name".into(),
            },
            TableImportMappingInput {
                source_column: 1,
                table_column: "qty".into(),
            },
            TableImportMappingInput {
                source_column: 2,
                table_column: "note".into(),
            },
        ];
        let imported = app
            .run_table_import(
                &id,
                &schema,
                "items",
                "live-import-good",
                TableImportInput {
                    source: source(&good, TableImportFormat::Csv),
                    mapping: mapping.clone(),
                },
            )
            .await
            .expect("import good file");
        assert_eq!(imported.rows_imported, 2);
        assert!(!imported.cancelled);
        let rows = app
            .execute_query(
                &id,
                &format!("SELECT name, note, doubled FROM {schema}.items ORDER BY id"),
            )
            .await
            .expect("read imported rows");
        assert_eq!(rows.rows[0]["name"], "Ann, A");
        assert_eq!(rows.rows[0]["note"], "multi\nline");
        assert!(rows.rows[1]["note"].is_null(), "an empty field is NULL");
        assert_eq!(rows.rows[1]["doubled"], 4);

        // The authorization was consumed.
        assert!(app
            .run_table_import(
                &id,
                &schema,
                "items",
                "live-import-again",
                TableImportInput {
                    source: source(&good, TableImportFormat::Csv),
                    mapping: mapping.clone(),
                }
            )
            .await
            .is_err());

        app.authorize_import_file(&bad.to_string_lossy())
            .await
            .expect("authorize bad file");
        let error = app
            .run_table_import(
                &id,
                &schema,
                "items",
                "live-import-bad",
                TableImportInput {
                    source: source(&bad, TableImportFormat::Csv),
                    mapping: mapping[..2].to_vec(),
                },
            )
            .await
            .expect_err("an invalid integer fails the import");
        assert!(
            matches!(error, ApplicationError::Core(CoreError::Postgres(_))),
            "{error}"
        );
        assert_eq!(
            count_rows(&app, &id, &schema).await,
            2,
            "the valid row before the failure was rolled back"
        );

        app.authorize_import_file(&json.to_string_lossy())
            .await
            .expect("authorize json");
        let preview = app
            .preview_table_import(
                &id,
                &schema,
                "items",
                source(&json, TableImportFormat::Json),
            )
            .await
            .expect("json preview");
        assert_eq!(preview.source_columns, vec!["qty", "name", "note"]);
        let imported = app
            .run_table_import(
                &id,
                &schema,
                "items",
                "live-import-json",
                TableImportInput {
                    source: source(&json, TableImportFormat::Json),
                    mapping: vec![
                        TableImportMappingInput {
                            source_column: 0,
                            table_column: "qty".into(),
                        },
                        TableImportMappingInput {
                            source_column: 1,
                            table_column: "name".into(),
                        },
                        TableImportMappingInput {
                            source_column: 2,
                            table_column: "note".into(),
                        },
                    ],
                },
            )
            .await
            .expect("import json");
        assert_eq!(imported.rows_imported, 1);
        assert_eq!(count_rows(&app, &id, &schema).await, 3);
    })
    .catch_unwind()
    .await;

    let cleanup = app
        .execute_query(&id, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await;
    let _ = app.disconnect(&id).await;
    let removed = app.delete_connection(&id).await;
    let _ = std::fs::remove_dir_all(&dir);
    match scenario {
        Ok(()) => {
            cleanup.expect("drop the import fixture");
            removed.expect("remove metadata");
        }
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

#[tokio::test]
#[ignore]
async fn other_databases_open_as_sessions_of_the_same_connection() {
    let password = secrets::get_password(&env("DRACO_TEST_CONN_ID"))
        .await
        .expect("source password available in Secret Service");
    let id = format!("draco-live-databases-{}", std::process::id());
    let database = format!("draco_live_db_{}", std::process::id());
    let app = Application::new();
    let scenario = AssertUnwindSafe(async {
        app.save_connection_with_secrets(
            live_input(&id, "Live databases", false),
            Some(&password),
            None,
            None,
        )
        .await
        .expect("save connection");
        app.connect(&id, &password, 30_000, None, None)
            .await
            .expect("connect");
        app.execute_query(&id, &format!("CREATE DATABASE {database}"))
            .await
            .expect("create the second database");

        let databases = app.list_databases(&id).await.expect("list databases");
        assert!(databases.iter().all(|view| view.name != "template0"));
        let current = databases.iter().find(|view| view.current).unwrap();
        assert_eq!(
            (&current.name, &current.session_id),
            (&env("DRACO_TEST_DB"), &id)
        );
        assert!(databases.iter().any(|view| view.name == database));

        let session = app.open_database(&id, &database).await.expect("open");
        assert_eq!(session.parent_id.as_deref(), Some(id.as_str()));
        assert_eq!(session.label, format!("Live databases / {database}"));
        let row = app
            .execute_query(&session.id, "SELECT current_database()::text AS name")
            .await
            .expect("query the other database");
        assert_eq!(row.rows[0]["name"], database.as_str());
        app.execute_script(&session.id, "CREATE SCHEMA only_here")
            .await
            .expect("write in the other database");
        let has_schema = |schemas: Vec<draco_app::SchemaView>| {
            schemas.iter().any(|schema| schema.name == "only_here")
        };
        assert!(has_schema(app.list_schemas(&session.id).await.unwrap()));
        assert!(!has_schema(app.list_schemas(&id).await.unwrap()));
        let listed = app.list_connections().await.unwrap();
        assert!(listed.iter().any(|view| view.id == session.id));

        // A session is never saved or deleted as a connection, and an unknown database is refused.
        assert!(app
            .save_connection(live_input(&session.id, "x", false))
            .await
            .is_err());
        assert!(app.delete_connection(&session.id).await.is_err());
        assert!(app.open_database(&id, "draco_missing").await.is_err());

        app.disconnect(&session.id)
            .await
            .expect("close the session");
        assert!(app.list_schemas(&session.id).await.is_err());
        assert!(app.list_schemas(&id).await.is_ok());
        app.open_database(&id, &database).await.expect("reopen");
        app.disconnect(&id).await.expect("close the connection");
        assert!(app.list_schemas(&session.id).await.is_err());
    })
    .catch_unwind()
    .await;

    let _ = app.connect(&id, &password, 30_000, None, None).await;
    let dropped = app
        .execute_query(
            &id,
            &format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"),
        )
        .await;
    let removed = app.delete_connection(&id).await;
    if let Err(panic) = scenario {
        std::panic::resume_unwind(panic);
    }
    dropped.expect("drop the second database");
    removed.expect("remove the temporary connection");
}

#[tokio::test]
#[ignore]
async fn table_data_is_sorted_and_filtered_by_the_server() {
    use draco_app::{BrowseFilter, BrowseOperator, BrowseSort, BrowseTableView};
    let password = secrets::get_password(&env("DRACO_TEST_CONN_ID"))
        .await
        .expect("source password available in Secret Service");
    let id = format!("draco-live-browse-{}", std::process::id());
    let schema = format!("draco_live_browse_{}", std::process::id());
    let app = Application::new();
    let scenario = AssertUnwindSafe(async {
        app.save_connection(live_input(&id, "Live browse", false))
            .await
            .expect("save connection");
        app.connect(&id, &password, 30_000, None, None)
            .await
            .expect("connect");
        app.execute_script(
            &id,
            &format!(
                "CREATE SCHEMA {schema}; CREATE TYPE {schema}.mood AS ENUM ('sad', 'happy'); \
                 CREATE TABLE {schema}.items (id integer PRIMARY KEY, \"Nome Completo\" varchar(8), \
                     price numeric(8,2), day date, mood {schema}.mood, extra json); \
                 INSERT INTO {schema}.items SELECT g, 'Item ' || g % 3, g / 2.0, DATE '2026-01-01' + g, \
                     CASE WHEN g % 2 = 0 THEN 'sad' ELSE 'happy' END::{schema}.mood, '{{}}' \
                 FROM generate_series(1, 30) g; \
                 INSERT INTO {schema}.items VALUES (31, '50%_off', NULL, NULL, NULL, NULL); \
                 CREATE TABLE {schema}.keyless AS SELECT g AS n, 1 AS same FROM generate_series(1, 30) g; \
                 CREATE VIEW {schema}.items_view AS SELECT * FROM {schema}.items; \
                 CREATE INDEX items_day ON {schema}.items (day); \
                 CREATE TABLE {schema}.ref_a (item integer REFERENCES {schema}.items); \
                 CREATE TABLE {schema}.ref_b (item integer REFERENCES {schema}.items)"
            ),
        )
        .await
        .expect("create the fixture");

        // Foreign keys of other tables point at the primary key index and must not repeat it.
        let detail = app.table_detail(&id, &schema, "items").await.expect("detail").detail;
        let indexes: Vec<_> = detail["indexes"]
            .as_array()
            .expect("indexes")
            .iter()
            .map(|index| (index["name"].clone(), index["constraint_name"].clone()))
            .collect();
        assert_eq!(
            indexes,
            [("items_pkey".into(), "items_pkey".into()), ("items_day".into(), serde_json::Value::Null)]
        );

        let browse = |table: &'static str, offset, limit, sort: Option<(&str, bool)>, filters: Vec<(&str, BrowseOperator, &str)>| {
            let sort = sort.map(|(column, descending)| BrowseSort { column: column.into(), descending });
            let filters = filters
                .into_iter()
                .map(|(column, operator, value)| BrowseFilter { column: column.into(), operator, value: value.into() })
                .collect();
            let (app, id, schema) = (&app, &id, &schema);
            async move { app.browse_table_data(id, schema, table, offset, limit, sort, filters).await }
        };
        let ids = |view: &BrowseTableView, column: &str| {
            view.rows.iter().map(|row| row[column].parse::<i64>().unwrap()).collect::<Vec<_>>()
        };
        use BrowseOperator::*;

        let first = browse("items", 0, 3, Some(("price", false)), vec![]).await.unwrap();
        assert_eq!(ids(&first, "id"), [1, 2, 3]);
        assert_eq!(first.total, 31);
        assert_eq!(first.column_types[1..4], ["character varying(8)", "numeric(8,2)", "date"]);

        // Ten rows share each name: the key keeps every row on exactly one page.
        let mut seen = Vec::new();
        for page in 0..4 {
            seen.extend(ids(&browse("items", page * 10, 10, Some(("Nome Completo", true)), vec![]).await.unwrap(), "id"));
        }
        seen.sort_unstable();
        assert_eq!(seen, (1..=31).collect::<Vec<_>>());
        let mut seen = Vec::new();
        for page in 0..3 {
            seen.extend(ids(&browse("keyless", page * 10, 10, Some(("same", false)), vec![]).await.unwrap(), "n"));
        }
        seen.sort_unstable();
        assert_eq!(seen, (1..=30).collect::<Vec<_>>());

        for (filters, expected) in [
            (vec![("id", Equals, "7")], 1),
            (vec![("id", GreaterThan, "9"), ("id", LessThan, "12")], 2),
            (vec![("day", LessThan, "2026-01-04")], 2),
            (vec![("mood", Equals, "happy")], 15),
            (vec![("price", IsNull, "")], 1),
            (vec![("price", IsNotNull, "")], 30),
            (vec![("Nome Completo", Contains, "ITEM 1")], 10),
            // LIKE wildcards are plain text, and a value longer than the column is not cut.
            (vec![("Nome Completo", Contains, "%_")], 1),
            (vec![("Nome Completo", Equals, "50%_off and more")], 0),
            (vec![("Nome Completo", Equals, "' OR 1=1 --")], 0),
        ] {
            let view = browse("items_view", 0, 200, None, filters.clone()).await.unwrap();
            assert_eq!((view.total, view.rows.len()), (expected, expected as usize), "{filters:?}");
        }

        for (sort, filters, key) in [
            (None, vec![("id", Equals, "abc")], "validation.filterValueDoesNotMatch"),
            (None, vec![("mood", Equals, "angry")], "validation.filterValueDoesNotMatch"),
            (None, vec![("extra", Equals, "{}")], "validation.columnTypeDoesNotSupportThis"),
            (Some(("extra", false)), vec![], "validation.columnTypeDoesNotSupportThis"),
            (Some(("id; DROP TABLE items", false)), vec![], "validation.columnDoesNotBelongToThe"),
        ] {
            match browse("items", 0, 10, sort, filters).await {
                Err(ApplicationError::InvalidInput(validation)) => assert_eq!(validation.key, key),
                other => panic!("expected {key}, got {other:?}"),
            }
        }
    })
    .catch_unwind()
    .await;

    let cleanup = app
        .execute_query(&id, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await;
    let _ = app.disconnect(&id).await;
    let removed = app.delete_connection(&id).await;
    if let Err(panic) = scenario {
        std::panic::resume_unwind(panic);
    }
    cleanup.expect("drop the fixture");
    removed.expect("remove the temporary connection");
}

#[tokio::test]
#[ignore]
async fn editor_results_carry_column_types_and_server_notices() {
    let password = secrets::get_password(&env("DRACO_TEST_CONN_ID"))
        .await
        .expect("source password available in Secret Service");
    let id = format!("draco-live-notices-{}", std::process::id());
    let app = Application::new();
    let scenario = AssertUnwindSafe(async {
        app.save_connection(live_input(&id, "Live notices", false))
            .await
            .expect("save connection");
        app.connect(&id, &password, 30_000, None, None)
            .await
            .expect("connect");
        let typed = app
            .execute_query(
                &id,
                "SELECT 1 AS a, 2::numeric(8,2) AS b, ARRAY['x'] AS c, now() AS d WHERE false",
            )
            .await
            .expect("typed query");
        assert_eq!(
            typed.column_types,
            ["integer", "numeric", "text[]", "timestamp with time zone"]
        );
        assert!(typed.notices.is_empty());

        let raise = |text: &str| {
            format!(
                "DO $$ BEGIN RAISE NOTICE '{text}' USING HINT = 'dica'; RAISE WARNING 'w'; END $$"
            )
        };
        // Sessions running at the same time never mix their messages.
        let (first, second) = (raise("first"), raise("second"));
        let (first, second) = tokio::join!(
            app.execute_query(&id, &first),
            app.execute_script(&id, &second)
        );
        for (result, text) in [(first, "first"), (second, "second")] {
            let notices = result.expect("notices").notices;
            assert_eq!(notices.len(), 2, "{notices:?}");
            assert_eq!(notices[0].message, text);
            assert_eq!(notices[0].hint.as_deref(), Some("dica"));
        }
        let quiet = app.execute_query(&id, "SELECT 1").await.expect("quiet");
        assert!(quiet.notices.is_empty(), "an earlier message came back");
        let flood = app
            .execute_query(
                &id,
                "DO $$ BEGIN FOR i IN 1..2000 LOOP RAISE NOTICE '%', i; END LOOP; END $$",
            )
            .await
            .expect("flood");
        assert_eq!(flood.notices.len(), 500);
    })
    .catch_unwind()
    .await;
    let _ = app.delete_connection(&id).await;
    if let Err(panic) = scenario {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
#[ignore]
async fn table_sql_recreates_the_table_and_sessions_are_terminated() {
    let password = secrets::get_password(&env("DRACO_TEST_CONN_ID"))
        .await
        .expect("source password available in Secret Service");
    let id = format!("draco-live-ddl-{}", std::process::id());
    let locked = format!("draco-live-ddl-ro-{}", std::process::id());
    let schema = format!("draco_live_ddl_{}", std::process::id());
    let app = Application::new();
    let scenario = AssertUnwindSafe(async {
        for (id, read_only) in [(&id, false), (&locked, true)] {
            app.save_connection(live_input(id, "Live DDL", read_only))
                .await
                .expect("save connection");
            app.connect(id, &password, 30_000, None, None)
                .await
                .expect("connect");
        }
        app.execute_script(
            &id,
            &format!(
                "CREATE SCHEMA {schema}; SET search_path = {schema}; \
                 CREATE TABLE base (note text); \
                 CREATE UNLOGGED TABLE \"Order\" (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, \
                     qty int NOT NULL DEFAULT 1 CHECK (qty > 0), twice int GENERATED ALWAYS AS (qty * 2) STORED) INHERITS (base); \
                 CREATE INDEX order_qty ON \"Order\" (qty DESC) WHERE qty > 5; \
                 COMMENT ON TABLE \"Order\" IS 'it''s'; COMMENT ON COLUMN \"Order\".qty IS 'how many'; \
                 CREATE TABLE logs (id int, day date, PRIMARY KEY (id, day)) PARTITION BY RANGE (day); \
                 CREATE INDEX ON logs (day); \
                 CREATE TABLE logs_26 PARTITION OF logs FOR VALUES FROM ('2026-01-01') TO ('2027-01-01'); \
                 CREATE INDEX logs_26_id ON logs_26 (id); \
                 CREATE MATERIALIZED VIEW counted AS SELECT count(*) AS n FROM logs; RESET search_path;"
            ),
        )
        .await
        .expect("fixture");
        let ddl = async |table: &str| app.table_detail(&id, &schema, table).await.expect("detail").ddl;
        for table in ["Order", "logs_26"] {
            let before = ddl(table).await;
            app.execute_script(&id, &format!("DROP TABLE {schema}.\"{table}\"; {before}"))
                .await
                .unwrap_or_else(|error| panic!("{error}: {before}"));
            assert_eq!(ddl(table).await, before);
        }
        let order = ddl("Order").await;
        for part in ["UNLOGGED", "INHERITS", "IDENTITY", "STORED", "WHERE (qty > 5)", "'it''s'", "how many"] {
            assert!(order.contains(part), "{part}: {order}");
        }
        let partition = ddl("logs_26").await;
        assert!(partition.contains("PARTITION OF") && partition.contains("logs_26_id"));
        assert_eq!(partition.matches("CREATE INDEX").count(), 1, "{partition}");
        assert!(ddl("counted").await.starts_with("CREATE MATERIALIZED VIEW"));

        // A session of the other connection waits, is found and is closed.
        let waiting = app.execute_query(&locked, "SELECT pg_sleep(20) /* draco victim */");
        let closing = async {
            for _ in 0..50 {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                let admin = app.admin(&id).await.expect("admin");
                let found = admin.activity.as_array().and_then(|rows| {
                    rows.iter()
                        .find(|row| {
                            row["state"] == "active"
                                && row["query"].as_str().is_some_and(|sql| sql.contains("draco victim"))
                        })
                        .cloned()
                });
                if let Some(row) = found {
                    let pid = row["pid"].as_i64().expect("pid") as i32;
                    let start = row["backend_start"].as_str().expect("start").to_string();
                    assert!(matches!(
                        app.terminate_session(&locked, pid, &start).await,
                        Err(draco_app::ApplicationError::ReadOnly(_))
                    ));
                    assert!(app.terminate_session(&id, pid, "1.5").await.is_err());
                    app.terminate_session(&id, pid, &start).await.expect("terminate");
                    return;
                }
            }
            panic!("the waiting session was not listed");
        };
        let (waited, ()) = tokio::join!(waiting, closing);
        assert!(waited.is_err(), "the closed session kept running");
        app.execute_query(&locked, "SELECT 1").await.expect("the pool opens another session");
    })
    .catch_unwind()
    .await;
    let _ = app
        .execute_script(&id, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await;
    let _ = app.delete_connection(&id).await;
    let _ = app.delete_connection(&locked).await;
    if let Err(panic) = scenario {
        std::panic::resume_unwind(panic);
    }
}

#[tokio::test]
#[ignore]
async fn plain_queries_open_in_pages_and_anything_else_runs_whole() {
    let _store = isolated_store().await;
    let password = secrets::get_password(&env("DRACO_TEST_CONN_ID"))
        .await
        .expect("source password available in Secret Service");
    let app = Application::new();
    let id = format!("draco-live-pages-{}", std::process::id());
    let schema = format!("draco_pages_{}", std::process::id());
    let scenario = AssertUnwindSafe(async {
        app.save_connection(live_input(&id, "pages", false))
            .await
            .expect("save connection");
        app.connect(&id, &password, 30_000, None, None)
            .await
            .expect("connect");
        app.execute_script(
            &id,
            &format!(
                "CREATE SCHEMA {schema};
                 CREATE TABLE {schema}.\"CompanyUser\" AS
                   SELECT n AS id, repeat('x', 200) AS name FROM generate_series(1, 280000) AS n;
                 CREATE TABLE {schema}.log (n int);
                 CREATE FUNCTION {schema}.record(n int) RETURNS int LANGUAGE sql AS
                   $$ INSERT INTO {schema}.log VALUES (n) RETURNING n $$;
                 CREATE FUNCTION {schema}.sneaky(n int) RETURNS int STABLE LANGUAGE plpgsql AS
                   $$ BEGIN PERFORM {schema}.record(n); RETURN n; END $$"
            ),
        )
        .await
        .expect("fixture");

        let sql = format!("select * from {schema}.\"CompanyUser\"; ");
        let first = app
            .execute_paged_query(&id, "page-1", &sql)
            .await
            .expect("first page");
        assert_eq!((first.rows.len(), first.total_rows), (50, 50));
        assert_eq!(first.columns, ["id", "name"]);
        assert_eq!(first.column_types, ["integer", "text"]);
        assert_eq!(first.cursor.as_deref(), Some("page-1"));
        assert!(first.duration_ms < 2_000, "{} ms", first.duration_ms);
        assert_eq!(
            app.count_query_rows(&id, "count-1", &sql).await.unwrap(),
            280_000
        );
        let mut ids: Vec<i64> = first
            .rows
            .iter()
            .map(|row| row["id"].as_i64().unwrap())
            .collect();
        for limit in [50, 50, 9_850] {
            let page = app.fetch_result_page("page-1", limit).await.unwrap();
            assert_eq!(page.rows.len(), limit);
            assert!(page.has_more);
            ids.extend(page.rows.iter().map(|row| row["id"].as_i64().unwrap()));
        }
        assert_eq!(ids.len(), 10_000);
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 10_000, "a row came twice");

        // A new result replaces the open one, and the pool never runs out.
        for round in 0..8 {
            let token = format!("replaced-{round}");
            app.execute_paged_query(&id, &token, &sql).await.unwrap();
        }
        assert!(app.fetch_result_page("page-1", 50).await.is_err());
        app.close_result("replaced-7").await;
        assert!(app.fetch_result_page("replaced-7", 50).await.is_err());

        // The end of the result closes it.
        let short = format!("SELECT * FROM {schema}.\"CompanyUser\" WHERE id <= 70 ORDER BY id");
        app.execute_paged_query(&id, "short", &short).await.unwrap();
        let last = app.fetch_result_page("short", 50).await.unwrap();
        assert_eq!((last.rows.len(), last.has_more), (20, false));
        assert_eq!(last.rows[19]["id"], 70);
        assert!(app.fetch_result_page("short", 50).await.is_err());
        let small = app
            .execute_paged_query(&id, "small", "-- one\nSELECT 1 AS one")
            .await
            .unwrap();
        assert!(small.cursor.is_none());

        // What writes runs once and to its end, even through a function declared as stable.
        for (function, rows) in [("record", 120), ("sneaky", 120)] {
            let whole = app
                .execute_paged_query(
                    &id,
                    function,
                    &format!("SELECT {schema}.{function}(n) FROM generate_series(1, 120) AS n"),
                )
                .await
                .unwrap_or_else(|error| panic!("{function}: {error:?}"));
            assert!(whole.cursor.is_none());
            assert_eq!(whole.rows.len(), rows);
        }
        let update = format!(
            "WITH gone AS (DELETE FROM {schema}.\"CompanyUser\" WHERE id > 279900 RETURNING id) \
             SELECT * FROM gone"
        );
        let deleted = app.execute_paged_query(&id, "cte", &update).await.unwrap();
        assert_eq!((deleted.rows.len(), deleted.cursor), (100, None));
        let locked = format!("SELECT id FROM {schema}.\"CompanyUser\" LIMIT 60 FOR UPDATE");
        let locked = app.execute_paged_query(&id, "lock", &locked).await.unwrap();
        assert_eq!((locked.rows.len(), locked.cursor), (60, None));
        let logged = app
            .execute_query(&id, &format!("SELECT count(*) AS n FROM {schema}.log"))
            .await
            .unwrap();
        assert_eq!(logged.rows[0]["n"], 240);
        let shown = app
            .execute_paged_query(&id, "show", "SHOW server_version")
            .await
            .unwrap();
        assert_eq!(shown.rows.len(), 1);

        // Errors keep PostgreSQL's own message, and none leaves a transaction behind.
        for sql in ["SELECT nothing_here", "SELECT 1; SELECT 2", "SELECT 1/0"] {
            assert!(app.execute_paged_query(&id, "bad", sql).await.is_err());
        }
        app.execute_paged_query(
            &id,
            "late",
            "SELECT 100 / (60 - n) AS v FROM generate_series(1, 100) AS n",
        )
        .await
        .expect("the error is past the first page");
        assert!(app.fetch_result_page("late", 50).await.is_err());
        let open = app
            .execute_query(
                &id,
                "SELECT count(*) AS n FROM pg_stat_activity \
                 WHERE application_name LIKE 'draco-%' AND state LIKE 'idle in transaction%'",
            )
            .await
            .unwrap();
        assert_eq!(open.rows[0]["n"], 0);

        // Cancelling reaches a first page that is still running.
        let (slow, cancelled) = tokio::join!(
            app.execute_paged_query(
                &id,
                "slow",
                "SELECT count(*) FROM generate_series(1, 20000) a, generate_series(1, 200000) b",
            ),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                app.cancel_query_operation("slow").await
            }
        );
        cancelled.expect("cancel");
        assert!(slow.is_err());

        app.execute_paged_query(&id, "open", &sql).await.unwrap();
        app.disconnect(&id).await.unwrap();
        assert!(app.fetch_result_page("open", 50).await.is_err());
        app.connect(&id, &password, 30_000, None, None)
            .await
            .expect("reconnect");
    })
    .catch_unwind()
    .await;
    let _ = app
        .execute_script(&id, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await;
    let _ = app.delete_connection(&id).await;
    if let Err(panic) = scenario {
        std::panic::resume_unwind(panic);
    }
}

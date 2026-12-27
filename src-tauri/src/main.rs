#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod sql_files;

use sql_files::{SqlFileView, SqlFiles};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::{fs, io};

use draco_app::{
    AdminView, AlterTableInput, AlterTablePreviewView, Application, ApplicationError,
    AssistantMessageView, AssistantReplyView, BackupFormat, BackupOptionsInput, BrowseFilter,
    BrowseSort, BrowseTableView, CompletionDataView, ConnectionFolder, ConnectionImportPreviewView,
    ConnectionImportResultView, ConnectionImportSource, ConnectionInput, ConnectionView,
    CreateRoleInput, CreateTableInput, CronJobInput, CronJobRunView, CronJobsView, DashboardView,
    DatabaseView, DeleteTableRowInput, ErdView, ExtensionsView, FileAuthorizationPurpose,
    FinishedOperation, FunctionDefinitionView, GithubBranch, GithubConnection, GithubPullRequest,
    GithubRepository, GithubSettings, Health, HistoryView, InsertTableRowInput, OperationOutcome,
    ParsedConnectionUrlView, PreferencesView, QueryResult, QueryStatsView, ReplicationStatus,
    RestoreOptionsInput, ResultPage, RoleView, SchemaDiffInput, SchemaDiffView, SchemaObjectView,
    SchemaView, SearchResultView, SnippetInput, SnippetView, TableDetailView, TableImportFileView,
    TableImportInput, TableImportPreviewView, TableImportResultView, TableImportSourceInput,
    TableMaintenanceOperation, TableView, ToolResultView, TriggerInput, UpdateRoleInput,
    UpdateStatusView, UpdateTableCellInput,
};
use draco_core::assistant::{Provider, Settings};
use draco_core::postgres::queries::DashboardActivity;
use serde::{Deserialize, Serialize};
use tauri::{Manager, State};
use tauri_plugin_notification::NotificationExt;

/// IPC error envelope. `code` is a stable category. `key`, when present, is a stable interface
/// message key (see `frontend/dist/locales`) that the frontend translates; `message` stays as the
/// English fallback. PostgreSQL diagnostics never carry a key: database text is shown verbatim.
#[derive(Debug, Serialize)]
struct CommandError {
    code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<&'static str>,
    /// Named values for the `key` message, e.g. `{ "label": "label.schema" }`.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    params: std::collections::BTreeMap<&'static str, String>,
    message: String,
}

/// Error of a command that opens a connection: says why it failed. What PostgreSQL reported goes in
/// `detail`; every other reason is a fixed message, without driver, path or credential details.
fn connection_error(error: ApplicationError) -> CommandError {
    use draco_core::error::ConnectionFailure;
    let failure = match &error {
        ApplicationError::Core(core) if !core.is_certificate_rejected() && !core.is_pool_busy() => {
            core.connection_failure()
        }
        _ => None,
    };
    let Some(failure) = failure else {
        return error.into();
    };
    let mut params = std::collections::BTreeMap::new();
    let (key, message) = match failure {
        ConnectionFailure::Server(detail) => {
            params.insert("detail", detail);
            ("error.connect.server", "PostgreSQL refused the connection")
        }
        ConnectionFailure::Refused => (
            "error.connect.refused",
            "Nothing answers on this host and port",
        ),
        ConnectionFailure::HostNotFound => ("error.connect.hostNotFound", "The host was not found"),
        ConnectionFailure::TimedOut => (
            "error.connect.timedOut",
            "The server did not answer in time",
        ),
        ConnectionFailure::Unreachable => (
            "error.connect.unreachable",
            "The network cannot reach the host",
        ),
        ConnectionFailure::TlsUnsupported => (
            "error.connect.tlsUnsupported",
            "The server does not accept TLS",
        ),
        ConnectionFailure::Closed => ("error.connect.closed", "The server closed the connection"),
        ConnectionFailure::SshAuthentication => (
            "error.connect.sshAuthentication",
            "The SSH server refused the credentials",
        ),
        ConnectionFailure::SshHostKey => {
            ("error.connect.sshHostKey", "The SSH host key was refused")
        }
        ConnectionFailure::SshKeyFile => {
            ("error.connect.sshKeyFile", "The SSH key could not be used")
        }
        ConnectionFailure::Ssh => ("error.connect.ssh", "The SSH tunnel could not be opened"),
        ConnectionFailure::SecretStore => (
            "error.connect.secretStore",
            "The password store did not answer",
        ),
    };
    CommandError {
        code: "connection_failed",
        key: Some(key),
        params,
        message: message.to_string(),
    }
}

#[derive(Debug, Deserialize)]
struct ConnectionSecretRequest {
    input: ConnectionInput,
    password: Option<String>,
    ssh_password: Option<String>,
    jump_password: Option<String>,
}

impl From<ApplicationError> for CommandError {
    fn from(error: ApplicationError) -> Self {
        match error {
            ApplicationError::InvalidConnection(validation)
            | ApplicationError::InvalidInput(validation) => Self {
                code: "invalid_input",
                key: Some(validation.key),
                params: validation.params.into_iter().collect(),
                message: validation.message,
            },
            ApplicationError::ConnectionNotFound(id) => Self {
                code: "connection_not_found",
                key: Some("error.connection_not_found"),
                params: std::collections::BTreeMap::new(),
                message: format!("Connection '{id}' was not found"),
            },
            ApplicationError::ConnectionNotActive(id) => Self {
                code: "connection_not_active",
                key: Some("error.connection_not_active"),
                params: std::collections::BTreeMap::new(),
                message: format!("Connection '{id}' is not connected"),
            },
            ApplicationError::ReadOnly(id) => Self {
                code: "connection_read_only",
                key: Some("error.connection_read_only"),
                params: std::collections::BTreeMap::new(),
                message: format!("Connection '{id}' is read-only"),
            },
            ApplicationError::Assistant(validation) => Self {
                code: "assistant_error",
                key: Some(validation.key),
                params: validation.params.into_iter().collect(),
                message: validation.message,
            },
            ApplicationError::Operation(_) => Self {
                code: "operation_error",
                key: Some("error.operation_error"),
                params: std::collections::BTreeMap::new(),
                message: "The requested operation could not be completed".to_string(),
            },
            ApplicationError::Github(message) => Self {
                code: "github_error",
                key: None,
                params: std::collections::BTreeMap::new(),
                message,
            },
            // PostgreSQL's Display implementation is intentionally terse (often just "db error"),
            // so expose its source-chain diagnostic to the editor. Keep filesystem, Secret
            // Service and arbitrary backend details out of IPC responses.
            ApplicationError::Core(error) => match &error {
                draco_core::error::CoreError::Postgres(_) => Self {
                    code: "backend_error",
                    key: None,
                    params: std::collections::BTreeMap::new(),
                    message: error.detailed_message(),
                },
                _ if error.is_certificate_rejected() => Self {
                    code: "certificate_rejected",
                    key: Some("error.certificate_rejected"),
                    params: std::collections::BTreeMap::new(),
                    message: "The server certificate was refused".to_string(),
                },
                draco_core::error::CoreError::CaCertificates => Self {
                    code: "ca_certificates",
                    key: Some("error.ca_certificates"),
                    params: std::collections::BTreeMap::new(),
                    message: error.to_string(),
                },
                _ if error.is_pool_busy() => Self {
                    code: "connection_busy",
                    key: Some("error.connection_busy"),
                    params: std::collections::BTreeMap::new(),
                    message: "Every session of this connection is busy".to_string(),
                },
                draco_core::error::CoreError::DamagedFile(file) => Self {
                    code: "storage_damaged",
                    key: Some("error.storage_damaged"),
                    params: [("file", file.to_string())].into_iter().collect(),
                    message: error.to_string(),
                },
                _ => Self {
                    code: "backend_error",
                    key: Some("error.operation_error"),
                    params: std::collections::BTreeMap::new(),
                    message: "The requested operation could not be completed".to_string(),
                },
            },
        }
    }
}

#[tauri::command]
async fn health(state: State<'_, Application>) -> Result<Health, CommandError> {
    Ok(state.health())
}

#[tauri::command]
fn preferences(state: State<'_, Application>) -> Result<PreferencesView, CommandError> {
    Ok(state.preferences())
}

#[tauri::command]
fn save_preferences(
    state: State<'_, Application>,
    preferences: PreferencesView,
) -> Result<PreferencesView, CommandError> {
    state.save_preferences(preferences).map_err(Into::into)
}

#[tauri::command]
async fn check_for_updates(
    state: State<'_, Application>,
) -> Result<UpdateStatusView, CommandError> {
    state.check_for_updates().await.map_err(Into::into)
}

#[tauri::command]
async fn list_connections(
    state: State<'_, Application>,
) -> Result<Vec<ConnectionView>, CommandError> {
    Ok(state.list_connections().await?)
}

#[tauri::command]
async fn save_connection(
    state: State<'_, Application>,
    request: ConnectionSecretRequest,
) -> Result<ConnectionView, CommandError> {
    let ConnectionSecretRequest {
        input,
        password,
        ssh_password,
        jump_password,
    } = request;
    state
        .save_connection_with_secrets(
            input,
            password.as_deref().filter(|value| !value.is_empty()),
            ssh_password.as_deref().filter(|value| !value.is_empty()),
            jump_password.as_deref().filter(|value| !value.is_empty()),
        )
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn test_connection(
    state: State<'_, Application>,
    request: ConnectionSecretRequest,
) -> Result<(), CommandError> {
    let ConnectionSecretRequest {
        input,
        password,
        ssh_password,
        jump_password,
    } = request;
    state
        .test_connection(
            &input,
            password.as_deref().filter(|value| !value.is_empty()),
            ssh_password.as_deref().filter(|value| !value.is_empty()),
            jump_password.as_deref().filter(|value| !value.is_empty()),
        )
        .await
        .map_err(connection_error)
}

#[tauri::command]
fn parse_connection_url(
    state: State<'_, Application>,
    url: String,
) -> Result<ParsedConnectionUrlView, CommandError> {
    state.parse_connection_url(&url).map_err(Into::into)
}

#[tauri::command]
async fn preview_connection_imports(
    state: State<'_, Application>,
) -> Result<ConnectionImportPreviewView, CommandError> {
    state.preview_connection_imports().await.map_err(Into::into)
}

/// Reads a password or service file chosen in the native dialog; the path never reaches the
/// webview.
#[tauri::command]
async fn choose_connection_import_file(
    state: State<'_, Application>,
    source: ConnectionImportSource,
) -> Result<Option<ConnectionImportPreviewView>, CommandError> {
    let selected = tauri::async_runtime::spawn_blocking(move || {
        let title = match source {
            ConnectionImportSource::Pgpass => "Choose a PostgreSQL password file",
            ConnectionImportSource::Service => "Choose a PostgreSQL service file",
        };
        rfd::FileDialog::new().set_title(title).pick_file()
    })
    .await
    .map_err(|_| CommandError {
        code: "operation_error",
        key: Some("error.file_picker_unavailable"),
        params: std::collections::BTreeMap::new(),
        message: "The native file picker could not be opened".to_string(),
    })?;
    let Some(path) = selected else {
        return Ok(None);
    };
    state
        .preview_connection_import_file(&path, source)
        .await
        .map(Some)
        .map_err(Into::into)
}

#[tauri::command]
async fn import_connections(
    state: State<'_, Application>,
    keys: Vec<String>,
) -> Result<Vec<ConnectionImportResultView>, CommandError> {
    state.import_connections(keys).await.map_err(Into::into)
}

#[tauri::command]
async fn discard_connection_import(state: State<'_, Application>) -> Result<(), CommandError> {
    state.discard_connection_import().await;
    Ok(())
}

#[tauri::command]
fn list_connection_folders(
    state: State<'_, Application>,
) -> Result<Vec<ConnectionFolder>, CommandError> {
    state.list_connection_folders().map_err(Into::into)
}

#[tauri::command]
async fn save_connection_folder(
    state: State<'_, Application>,
    id: Option<String>,
    name: String,
    parent_id: Option<String>,
) -> Result<ConnectionFolder, CommandError> {
    state
        .save_connection_folder(id.as_deref(), &name, parent_id.as_deref())
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn delete_connection_folder(
    state: State<'_, Application>,
    id: String,
) -> Result<(), CommandError> {
    state
        .delete_connection_folder(&id)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn move_connection(
    state: State<'_, Application>,
    id: String,
    folder_id: Option<String>,
) -> Result<(), CommandError> {
    state
        .move_connection(&id, folder_id.as_deref())
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn delete_connection(state: State<'_, Application>, id: String) -> Result<(), CommandError> {
    state.delete_connection(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn connect_stored(
    state: State<'_, Application>,
    id: String,
    statement_timeout_ms: Option<u32>,
) -> Result<ConnectionView, CommandError> {
    state
        .connect_stored(&id, statement_timeout_ms.unwrap_or(30_000))
        .await
        .map_err(connection_error)
}

#[tauri::command]
async fn disconnect(state: State<'_, Application>, id: String) -> Result<(), CommandError> {
    state.disconnect(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn execute_query(
    state: State<'_, Application>,
    id: String,
    sql: String,
    operation_id: Option<String>,
) -> Result<QueryResult, CommandError> {
    match operation_id.as_deref() {
        Some(operation_id) => {
            state
                .execute_query_with_operation(&id, operation_id, &sql)
                .await
        }
        None => state.execute_query(&id, &sql).await,
    }
    .map_err(Into::into)
}

#[tauri::command]
async fn execute_paged_query(
    state: State<'_, Application>,
    id: String,
    sql: String,
    operation_id: String,
) -> Result<QueryResult, CommandError> {
    state
        .execute_paged_query(&id, &operation_id, &sql)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn fetch_result_page(
    state: State<'_, Application>,
    cursor: String,
    limit: usize,
) -> Result<ResultPage, CommandError> {
    state
        .fetch_result_page(&cursor, limit)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn count_query_rows(
    state: State<'_, Application>,
    id: String,
    sql: String,
    operation_id: String,
) -> Result<i64, CommandError> {
    state
        .count_query_rows(&id, &operation_id, &sql)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn close_result(state: State<'_, Application>, cursor: String) -> Result<(), CommandError> {
    state.close_result(&cursor).await;
    Ok(())
}

#[tauri::command]
async fn execute_script(
    state: State<'_, Application>,
    id: String,
    sql: String,
    operation_id: Option<String>,
) -> Result<QueryResult, CommandError> {
    match operation_id.as_deref() {
        Some(operation_id) => {
            state
                .execute_script_with_operation(&id, operation_id, &sql)
                .await
        }
        None => state.execute_script(&id, &sql).await,
    }
    .map_err(Into::into)
}

#[tauri::command]
async fn execute_explain(
    state: State<'_, Application>,
    id: String,
    sql: String,
    operation_id: Option<String>,
) -> Result<QueryResult, CommandError> {
    match operation_id.as_deref() {
        Some(operation_id) => {
            state
                .execute_explain_with_operation(&id, operation_id, &sql)
                .await
        }
        None => state.execute_explain(&id, &sql).await,
    }
    .map_err(Into::into)
}

#[tauri::command]
async fn cancel_query(
    state: State<'_, Application>,
    id: String,
    operation_id: Option<String>,
) -> Result<(), CommandError> {
    match operation_id.as_deref() {
        Some(operation_id) => state.cancel_query_operation(operation_id).await,
        None => state.cancel_query(&id).await,
    }
    .map_err(Into::into)
}

#[tauri::command]
fn list_history(state: State<'_, Application>) -> Result<Vec<HistoryView>, CommandError> {
    Ok(state.list_history())
}

#[tauri::command]
fn delete_history_entry(state: State<'_, Application>, id: String) -> Result<(), CommandError> {
    state.delete_history_entry(&id).map_err(Into::into)
}

#[tauri::command]
fn clear_history(state: State<'_, Application>) -> Result<(), CommandError> {
    state.clear_history().map_err(Into::into)
}

#[tauri::command]
fn list_snippets(state: State<'_, Application>) -> Result<Vec<SnippetView>, CommandError> {
    Ok(state.list_snippets())
}

#[tauri::command]
fn save_snippet(
    state: State<'_, Application>,
    input: SnippetInput,
) -> Result<SnippetView, CommandError> {
    state.save_snippet(input).map_err(Into::into)
}

#[tauri::command]
fn delete_snippet(state: State<'_, Application>, id: String) -> Result<(), CommandError> {
    state.delete_snippet(&id).map_err(Into::into)
}

#[tauri::command]
fn rename_snippet(
    state: State<'_, Application>,
    id: String,
    name: String,
) -> Result<(), CommandError> {
    state.rename_snippet(&id, &name).map_err(Into::into)
}

#[tauri::command]
async fn list_databases(
    state: State<'_, Application>,
    id: String,
) -> Result<Vec<DatabaseView>, CommandError> {
    state.list_databases(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn open_database(
    state: State<'_, Application>,
    id: String,
    database: String,
) -> Result<ConnectionView, CommandError> {
    state
        .open_database(&id, &database)
        .await
        .map_err(connection_error)
}

#[tauri::command]
async fn list_schemas(
    state: State<'_, Application>,
    id: String,
) -> Result<Vec<SchemaView>, CommandError> {
    state.list_schemas(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn list_tables(
    state: State<'_, Application>,
    id: String,
    schema: String,
) -> Result<Vec<TableView>, CommandError> {
    state.list_tables(&id, &schema).await.map_err(Into::into)
}

#[tauri::command]
async fn list_schema_objects(
    state: State<'_, Application>,
    id: String,
    schema: String,
) -> Result<Vec<SchemaObjectView>, CommandError> {
    state
        .list_schema_objects(&id, &schema)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn next_sequence_value(
    state: State<'_, Application>,
    id: String,
    schema: String,
    name: String,
) -> Result<String, CommandError> {
    state
        .next_sequence_value(&id, &schema, &name)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn set_sequence_value(
    state: State<'_, Application>,
    id: String,
    schema: String,
    name: String,
    value: String,
) -> Result<(), CommandError> {
    state
        .set_sequence_value(&id, &schema, &name, &value)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn completion_data(
    state: State<'_, Application>,
    id: String,
) -> Result<CompletionDataView, CommandError> {
    state.completion_data(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn global_search(
    state: State<'_, Application>,
    id: String,
    term: String,
) -> Result<Vec<SearchResultView>, CommandError> {
    state.global_search(&id, &term).await.map_err(Into::into)
}

#[tauri::command]
async fn dashboard(
    state: State<'_, Application>,
    id: String,
) -> Result<DashboardView, CommandError> {
    state.dashboard(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn dashboard_activity(
    state: State<'_, Application>,
    id: String,
) -> Result<DashboardActivity, CommandError> {
    state.dashboard_activity(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn table_detail(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
) -> Result<TableDetailView, CommandError> {
    state
        .table_detail(&id, &schema, &table)
        .await
        .map_err(Into::into)
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn browse_table_data(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
    offset: u64,
    limit: u32,
    sort: Option<BrowseSort>,
    filters: Option<Vec<BrowseFilter>>,
) -> Result<BrowseTableView, CommandError> {
    state
        .browse_table_data(
            &id,
            &schema,
            &table,
            offset,
            limit,
            sort,
            filters.unwrap_or_default(),
        )
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn update_table_cell(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
    input: UpdateTableCellInput,
) -> Result<(), CommandError> {
    state
        .update_table_cell(&id, &schema, &table, input)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn insert_table_row(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
    input: InsertTableRowInput,
) -> Result<(), CommandError> {
    state
        .insert_table_row(&id, &schema, &table, input)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn delete_table_row(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
    input: DeleteTableRowInput,
) -> Result<(), CommandError> {
    state
        .delete_table_row(&id, &schema, &table, input)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn create_schema(
    state: State<'_, Application>,
    id: String,
    schema: String,
) -> Result<(), CommandError> {
    state.create_schema(&id, &schema).await.map_err(Into::into)
}

#[tauri::command]
async fn create_table(
    state: State<'_, Application>,
    id: String,
    input: CreateTableInput,
) -> Result<(), CommandError> {
    state.create_table(&id, input).await.map_err(Into::into)
}

#[tauri::command]
async fn preview_alter_table(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
    input: AlterTableInput,
) -> Result<AlterTablePreviewView, CommandError> {
    state
        .preview_alter_table(&id, &schema, &table, input)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn alter_table(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
    input: AlterTableInput,
) -> Result<(), CommandError> {
    state
        .alter_table(&id, &schema, &table, input)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn create_sequence(
    state: State<'_, Application>,
    id: String,
    schema: String,
    name: String,
) -> Result<(), CommandError> {
    state
        .create_sequence(&id, &schema, &name)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn save_view_definition(
    state: State<'_, Application>,
    id: String,
    schema: String,
    name: String,
    ddl: String,
) -> Result<(), CommandError> {
    state
        .save_view_definition(&id, &schema, &name, &ddl)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn save_sequence_definition(
    state: State<'_, Application>,
    id: String,
    schema: String,
    name: String,
    ddl: String,
) -> Result<(), CommandError> {
    state
        .save_sequence_definition(&id, &schema, &name, &ddl)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn index_definition(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
    name: String,
) -> Result<String, CommandError> {
    state
        .index_definition(&id, &schema, &table, &name)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn save_index_definition(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
    name: String,
    ddl: String,
) -> Result<(), CommandError> {
    state
        .save_index_definition(&id, &schema, &table, &name, &ddl)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn create_trigger(
    state: State<'_, Application>,
    id: String,
    schema: String,
    input: TriggerInput,
) -> Result<(), CommandError> {
    state
        .create_trigger(&id, &schema, input)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn function_definitions(
    state: State<'_, Application>,
    id: String,
    schema: String,
    name: String,
) -> Result<Vec<FunctionDefinitionView>, CommandError> {
    state
        .function_definitions(&id, &schema, &name)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn validate_function_definition(
    state: State<'_, Application>,
    id: String,
    ddl: String,
) -> Result<Option<String>, CommandError> {
    state
        .validate_function_definition(&id, &ddl)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn save_function_definition(
    state: State<'_, Application>,
    id: String,
    ddl: String,
) -> Result<(), CommandError> {
    state
        .save_function_definition(&id, &ddl)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn save_trigger_definition(
    state: State<'_, Application>,
    id: String,
    ddl: String,
) -> Result<(), CommandError> {
    state
        .save_trigger_definition(&id, &ddl)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn run_routine(
    state: State<'_, Application>,
    id: String,
    schema: String,
    name: String,
    is_procedure: bool,
    params: Vec<Option<String>>,
) -> Result<QueryResult, CommandError> {
    state
        .run_routine(&id, &schema, &name, is_procedure, params)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn delete_routine(
    state: State<'_, Application>,
    id: String,
    schema: String,
    name: String,
    identity_arguments: String,
    is_procedure: bool,
) -> Result<(), CommandError> {
    state
        .delete_routine(&id, &schema, &name, &identity_arguments, is_procedure)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn delete_trigger(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
    name: String,
) -> Result<(), CommandError> {
    state
        .delete_trigger(&id, &schema, &table, &name)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn schema_diff(
    state: State<'_, Application>,
    input: SchemaDiffInput,
) -> Result<SchemaDiffView, CommandError> {
    state.schema_diff(input).await.map_err(Into::into)
}

#[tauri::command]
async fn erd(
    state: State<'_, Application>,
    id: String,
    schema: String,
) -> Result<ErdView, CommandError> {
    state.erd(&id, &schema).await.map_err(Into::into)
}

#[tauri::command]
async fn admin(state: State<'_, Application>, id: String) -> Result<AdminView, CommandError> {
    state.admin(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn replication_status(
    state: State<'_, Application>,
    id: String,
) -> Result<ReplicationStatus, CommandError> {
    state.replication_status(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn terminate_session(
    state: State<'_, Application>,
    id: String,
    pid: i32,
    backend_start: String,
) -> Result<(), CommandError> {
    state
        .terminate_session(&id, pid, &backend_start)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn cancel_activity(
    state: State<'_, Application>,
    id: String,
    pid: i32,
) -> Result<(), CommandError> {
    state.cancel_activity(&id, pid).await.map_err(Into::into)
}

#[tauri::command]
async fn list_cron_jobs(
    state: State<'_, Application>,
    id: String,
) -> Result<CronJobsView, CommandError> {
    state.list_cron_jobs(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn set_cron_job_active(
    state: State<'_, Application>,
    id: String,
    job_id: i64,
    active: bool,
) -> Result<(), CommandError> {
    state
        .set_cron_job_active(&id, job_id, active)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn create_cron_job(
    state: State<'_, Application>,
    id: String,
    input: CronJobInput,
) -> Result<(), CommandError> {
    state.create_cron_job(&id, input).await.map_err(Into::into)
}

#[tauri::command]
async fn update_cron_job(
    state: State<'_, Application>,
    id: String,
    job_id: i64,
    input: CronJobInput,
) -> Result<(), CommandError> {
    state
        .update_cron_job(&id, job_id, input)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn cron_job_runs(
    state: State<'_, Application>,
    id: String,
    job_id: i64,
) -> Result<Vec<CronJobRunView>, CommandError> {
    state.cron_job_runs(&id, job_id).await.map_err(Into::into)
}

#[tauri::command]
async fn delete_cron_job(
    state: State<'_, Application>,
    id: String,
    job_id: i64,
) -> Result<(), CommandError> {
    state.delete_cron_job(&id, job_id).await.map_err(Into::into)
}

#[tauri::command]
async fn list_roles(
    state: State<'_, Application>,
    id: String,
) -> Result<Vec<RoleView>, CommandError> {
    state.list_roles(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn create_role(
    state: State<'_, Application>,
    id: String,
    input: CreateRoleInput,
) -> Result<(), CommandError> {
    state.create_role(&id, input).await.map_err(Into::into)
}

#[tauri::command]
async fn update_role(
    state: State<'_, Application>,
    id: String,
    name: String,
    input: UpdateRoleInput,
) -> Result<(), CommandError> {
    state
        .update_role(&id, &name, input)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn delete_role(
    state: State<'_, Application>,
    id: String,
    name: String,
) -> Result<(), CommandError> {
    state.delete_role(&id, &name).await.map_err(Into::into)
}

#[tauri::command]
async fn run_backup(
    state: State<'_, Application>,
    id: String,
    operation_id: String,
    options: BackupOptionsInput,
) -> Result<ToolResultView, CommandError> {
    state
        .run_backup(&id, &operation_id, options)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn choose_backup_output(
    state: State<'_, Application>,
    format: BackupFormat,
) -> Result<Option<String>, CommandError> {
    let selected = tauri::async_runtime::spawn_blocking(move || {
        let mut dialog = rfd::FileDialog::new().set_title("Choose backup destination");
        dialog = match format {
            BackupFormat::Plain => dialog.add_filter("SQL backup", &["sql"]),
            BackupFormat::Custom => {
                dialog.add_filter("PostgreSQL custom backup", &["dump", "backup"])
            }
            BackupFormat::Directory => dialog,
        };
        dialog.save_file()
    })
    .await
    .map_err(|_| CommandError {
        code: "operation_error",
        key: Some("error.file_picker_unavailable"),
        params: std::collections::BTreeMap::new(),
        message: "The native file picker could not be opened".to_string(),
    })?;
    let Some(path) = selected else {
        return Ok(None);
    };
    let path = path.to_string_lossy().into_owned();
    state
        .authorize_file_path(&path, FileAuthorizationPurpose::Backup)
        .await
        .map_err(CommandError::from)?;
    Ok(Some(path))
}

#[tauri::command]
async fn choose_restore_input(
    state: State<'_, Application>,
) -> Result<Option<String>, CommandError> {
    let selected = tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("Choose PostgreSQL backup")
            .add_filter(
                "PostgreSQL backup",
                &["dump", "backup", "sql", "txt", "tar"],
            )
            .pick_file()
    })
    .await
    .map_err(|_| CommandError {
        code: "operation_error",
        key: Some("error.file_picker_unavailable"),
        params: std::collections::BTreeMap::new(),
        message: "The native file picker could not be opened".to_string(),
    })?;
    let Some(path) = selected else {
        return Ok(None);
    };
    let path = path.to_string_lossy().into_owned();
    state
        .authorize_file_path(&path, FileAuthorizationPurpose::Restore)
        .await
        .map_err(CommandError::from)?;
    Ok(Some(path))
}

/// Opens the native picker for a CSV or JSON file and authorizes it for the table import.
#[tauri::command]
async fn choose_table_import_file(
    state: State<'_, Application>,
) -> Result<Option<TableImportFileView>, CommandError> {
    let selected = tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("Choose a CSV or JSON file to import")
            .add_filter("CSV or JSON", &["csv", "tsv", "txt", "json"])
            .pick_file()
    })
    .await
    .map_err(|_| CommandError {
        code: "operation_error",
        key: Some("error.file_picker_unavailable"),
        params: std::collections::BTreeMap::new(),
        message: "The native file picker could not be opened".to_string(),
    })?;
    let Some(path) = selected else {
        return Ok(None);
    };
    let path = path.to_string_lossy().into_owned();
    state
        .authorize_import_file(&path)
        .await
        .map(Some)
        .map_err(Into::into)
}

#[tauri::command]
async fn preview_table_import(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
    source: TableImportSourceInput,
) -> Result<TableImportPreviewView, CommandError> {
    state
        .preview_table_import(&id, &schema, &table, source)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn run_table_import(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
    operation_id: String,
    input: TableImportInput,
) -> Result<TableImportResultView, CommandError> {
    state
        .run_table_import(&id, &schema, &table, &operation_id, input)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn list_extensions(
    state: State<'_, Application>,
    id: String,
) -> Result<ExtensionsView, CommandError> {
    state.list_extensions(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn install_extension(
    state: State<'_, Application>,
    id: String,
    name: String,
) -> Result<(), CommandError> {
    state
        .install_extension(&id, &name)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn drop_extension(
    state: State<'_, Application>,
    id: String,
    name: String,
) -> Result<(), CommandError> {
    state.drop_extension(&id, &name).await.map_err(Into::into)
}

#[tauri::command]
async fn query_stats(
    state: State<'_, Application>,
    id: String,
) -> Result<QueryStatsView, CommandError> {
    state.query_stats(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn reset_query_stats(state: State<'_, Application>, id: String) -> Result<(), CommandError> {
    state.reset_query_stats(&id).await.map_err(Into::into)
}

#[tauri::command]
async fn run_table_maintenance(
    state: State<'_, Application>,
    id: String,
    schema: String,
    table: String,
    operation: TableMaintenanceOperation,
) -> Result<(), CommandError> {
    state
        .run_table_maintenance(&id, &schema, &table, operation)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn run_restore(
    state: State<'_, Application>,
    id: String,
    operation_id: String,
    options: RestoreOptionsInput,
) -> Result<ToolResultView, CommandError> {
    state
        .run_restore(&id, &operation_id, options)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn cancel_operation(
    state: State<'_, Application>,
    operation_id: String,
) -> Result<(), CommandError> {
    state
        .cancel_operation(&operation_id)
        .await
        .map_err(Into::into)
}

/// Called by the interface when a query, script, plan, backup or restore ends. Only the kind,
/// outcome and duration cross the bridge; the text comes from a fixed catalog in `draco-app`.
/// Returns whether a notification was shown.
#[tauri::command]
fn operation_finished(
    app: tauri::AppHandle,
    state: State<'_, Application>,
    operation: FinishedOperation,
    outcome: OperationOutcome,
    duration_ms: u64,
    locale: String,
) -> Result<bool, CommandError> {
    let focused = app
        .get_webview_window("main")
        .and_then(|window| window.is_focused().ok())
        .unwrap_or(false);
    let Some(notification) = state.operation_notification(
        operation,
        outcome,
        std::time::Duration::from_millis(duration_ms),
        focused,
        &locale,
    ) else {
        return Ok(false);
    };
    Ok(app
        .notification()
        .builder()
        .title(notification.title)
        .body(notification.body)
        .show()
        .is_ok())
}

#[tauri::command]
async fn github_status(state: State<'_, Application>) -> Result<GithubConnection, CommandError> {
    state.github_status().await.map_err(Into::into)
}

#[tauri::command]
async fn connect_github(
    state: State<'_, Application>,
    settings: GithubSettings,
    token: String,
) -> Result<GithubConnection, CommandError> {
    state
        .connect_github(settings, &token)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn connect_github_token(
    state: State<'_, Application>,
    token: String,
) -> Result<GithubConnection, CommandError> {
    state.connect_github_token(&token).await.map_err(Into::into)
}

#[tauri::command]
async fn disconnect_github(state: State<'_, Application>) -> Result<(), CommandError> {
    state.disconnect_github().await.map_err(Into::into)
}

#[tauri::command]
async fn choose_programming_workspace() -> Option<String> {
    tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("Choose Programming workspace")
            .pick_folder()
            .map(|path| path.to_string_lossy().into_owned())
    })
    .await
    .ok()
    .flatten()
}

fn sql_file_error(error: sql_files::SqlFileError) -> CommandError {
    use sql_files::SqlFileError;
    let (key, message) = match error {
        SqlFileError::TooLarge => ("error.sqlFile.tooLarge", "The file is larger than 10 MB"),
        SqlFileError::NotUtf8 => ("error.sqlFile.notUtf8", "The file is not UTF-8 text"),
        SqlFileError::Changed => (
            "error.sqlFile.changed",
            "Another program changed the file since it was opened",
        ),
        SqlFileError::Io(error) => match error.kind() {
            io::ErrorKind::NotFound => ("error.sqlFile.notFound", "The file no longer exists"),
            io::ErrorKind::PermissionDenied => (
                "error.sqlFile.denied",
                "The system denied access to the file",
            ),
            _ => ("error.sqlFile.io", "The file could not be read or written"),
        },
    };
    CommandError {
        code: "filesystem_error",
        key: Some(key),
        params: std::collections::BTreeMap::new(),
        message: message.to_string(),
    }
}

fn file_picker_unavailable() -> CommandError {
    CommandError {
        code: "operation_error",
        key: Some("error.file_picker_unavailable"),
        params: std::collections::BTreeMap::new(),
        message: "The native file picker could not be opened".to_string(),
    }
}

/// Opens a SQL file chosen in the native dialog; `None` when the user gave up.
#[tauri::command]
async fn open_sql_file(
    files: State<'_, Arc<SqlFiles>>,
) -> Result<Option<SqlFileView>, CommandError> {
    let files = files.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_title("Open SQL file")
            .add_filter("SQL", &["sql"])
            .add_filter("*", &["*"])
            .pick_file()
            .map(|path| files.open(path).map_err(sql_file_error))
            .transpose()
    })
    .await
    .map_err(|_| file_picker_unavailable())?
}

/// Saves the editor to `file_id`, a file opened or saved before, or to one chosen in the native
/// dialog; `None` when the user gave up.
#[tauri::command]
async fn save_sql_file(
    files: State<'_, Arc<SqlFiles>>,
    content: String,
    file_id: Option<u64>,
    suggested_name: Option<String>,
) -> Result<Option<SqlFileView>, CommandError> {
    let files = files.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(file_id) = file_id {
            if let Some(saved) = files.save(file_id, &content).map_err(sql_file_error)? {
                return Ok(Some(saved));
            }
        }
        let name = suggested_name
            .as_deref()
            .and_then(|name| Path::new(name).file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "query.sql".to_string());
        rfd::FileDialog::new()
            .set_title("Save SQL file")
            .add_filter("SQL", &["sql"])
            .set_file_name(name)
            .save_file()
            .map(|path| {
                files
                    .save_as(sql_files::with_sql_extension(path), &content)
                    .map_err(sql_file_error)
            })
            .transpose()
    })
    .await
    .map_err(|_| file_picker_unavailable())?
}

#[tauri::command]
fn save_programming_file(
    workspace: String,
    relative_path: String,
    content: String,
) -> Result<(), CommandError> {
    let relative = Path::new(&relative_path);
    if relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
        || relative
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("sql")
    {
        return Err(CommandError {
            code: "invalid_input",
            key: Some("validation.programmingFileRelative"),
            params: std::collections::BTreeMap::new(),
            message: "Programming files must be relative .sql paths inside the selected workspace."
                .into(),
        });
    }
    let workspace = PathBuf::from(workspace);
    if !workspace.is_absolute() {
        return Err(CommandError {
            code: "invalid_input",
            key: Some("validation.workspaceFolderInvalid"),
            params: std::collections::BTreeMap::new(),
            message: "Choose a valid local workspace folder.".into(),
        });
    }
    let destination = workspace.join(relative);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|error| CommandError {
            code: "filesystem_error",
            key: None,
            params: std::collections::BTreeMap::new(),
            message: error.to_string(),
        })?;
    }
    fs::write(destination, content).map_err(|error| CommandError {
        code: "filesystem_error",
        key: None,
        params: std::collections::BTreeMap::new(),
        message: error.to_string(),
    })
}

#[tauri::command]
async fn list_programming_files(workspace: String) -> Result<Vec<String>, CommandError> {
    tauri::async_runtime::spawn_blocking(move || list_programming_files_sync(&workspace))
        .await
        .map_err(|error| CommandError {
            code: "filesystem_error",
            key: None,
            params: std::collections::BTreeMap::new(),
            message: error.to_string(),
        })?
}

fn list_programming_files_sync(workspace: &str) -> Result<Vec<String>, CommandError> {
    fn walk(root: &Path, current: &Path, files: &mut Vec<String>) -> io::Result<()> {
        for entry in fs::read_dir(current)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, files)?;
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("sql") {
                if let Ok(relative) = path.strip_prefix(root) {
                    files.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        Ok(())
    }
    let root = PathBuf::from(workspace);
    if !root.is_absolute() || !root.is_dir() {
        return Err(CommandError {
            code: "invalid_input",
            key: Some("validation.workspaceFolderInvalid"),
            params: std::collections::BTreeMap::new(),
            message: "Choose a valid local workspace folder.".into(),
        });
    }
    let mut files = Vec::new();
    walk(&root, &root, &mut files).map_err(|error| CommandError {
        code: "filesystem_error",
        key: None,
        params: std::collections::BTreeMap::new(),
        message: error.to_string(),
    })?;
    files.sort();
    Ok(files)
}

#[tauri::command]
fn read_programming_file(workspace: String, relative_path: String) -> Result<String, CommandError> {
    let relative = Path::new(&relative_path);
    if relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(CommandError {
            code: "invalid_input",
            key: Some("validation.programmingFilePathInvalid"),
            params: std::collections::BTreeMap::new(),
            message: "Invalid programming file path.".into(),
        });
    }
    fs::read_to_string(PathBuf::from(workspace).join(relative)).map_err(|error| CommandError {
        code: "filesystem_error",
        key: None,
        params: std::collections::BTreeMap::new(),
        message: error.to_string(),
    })
}

#[tauri::command]
async fn github_branches(state: State<'_, Application>) -> Result<Vec<GithubBranch>, CommandError> {
    state.github_branches().await.map_err(Into::into)
}

#[tauri::command]
async fn github_repositories(
    state: State<'_, Application>,
) -> Result<Vec<GithubRepository>, CommandError> {
    state.github_repositories().await.map_err(Into::into)
}

#[tauri::command]
fn select_github_repository(
    state: State<'_, Application>,
    owner: String,
    repository: String,
) -> Result<GithubConnection, CommandError> {
    state
        .select_github_repository(&owner, &repository)
        .map_err(Into::into)
}

#[tauri::command]
async fn github_file(
    state: State<'_, Application>,
    branch: String,
    path: String,
) -> Result<Option<String>, CommandError> {
    state.github_file(&branch, &path).await.map_err(Into::into)
}

#[tauri::command]
async fn github_commit_file(
    state: State<'_, Application>,
    branch: String,
    path: String,
    content: String,
    message: String,
) -> Result<String, CommandError> {
    state
        .github_commit_file(&branch, &path, &content, &message)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn github_compare(
    state: State<'_, Application>,
    base: String,
    head: String,
) -> Result<String, CommandError> {
    state.github_compare(&base, &head).await.map_err(Into::into)
}

#[tauri::command]
async fn github_create_pull_request(
    state: State<'_, Application>,
    title: String,
    body: String,
    head: String,
    base: String,
) -> Result<GithubPullRequest, CommandError> {
    state
        .github_create_pull_request(&title, &body, &head, &base)
        .await
        .map_err(Into::into)
}

#[tauri::command]
fn assistant_settings(state: State<'_, Application>) -> Result<Settings, CommandError> {
    Ok(state.assistant_settings())
}

#[tauri::command]
fn save_assistant_settings(
    state: State<'_, Application>,
    settings: Settings,
) -> Result<Settings, CommandError> {
    state.save_assistant_settings(settings).map_err(Into::into)
}

#[tauri::command]
async fn assistant_models(
    state: State<'_, Application>,
    provider: Provider,
) -> Result<Vec<String>, CommandError> {
    state.assistant_models(provider).await.map_err(Into::into)
}

#[tauri::command]
async fn save_assistant_key(
    state: State<'_, Application>,
    provider: Provider,
    key: String,
) -> Result<(), CommandError> {
    state
        .save_assistant_key(provider, &key)
        .await
        .map_err(Into::into)
}

#[tauri::command]
async fn clear_assistant_key(
    state: State<'_, Application>,
    provider: Provider,
) -> Result<(), CommandError> {
    state
        .clear_assistant_key(provider)
        .await
        .map_err(Into::into)
}

#[tauri::command]
fn assistant_history(
    state: State<'_, Application>,
    id: String,
) -> Result<Vec<AssistantMessageView>, CommandError> {
    Ok(state.assistant_history(&id))
}

#[tauri::command]
fn clear_assistant_history(state: State<'_, Application>, id: String) -> Result<(), CommandError> {
    state.clear_assistant_history(&id).map_err(Into::into)
}

#[tauri::command]
async fn assistant_send(
    state: State<'_, Application>,
    id: String,
    message: String,
) -> Result<AssistantReplyView, CommandError> {
    state
        .assistant_send(&id, &message)
        .await
        .map_err(Into::into)
}

fn builder() -> tauri::Builder<tauri::Wry> {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .manage(Application::new())
        .manage(Arc::new(SqlFiles::default()))
        .invoke_handler(tauri::generate_handler![
            health,
            open_sql_file,
            save_sql_file,
            operation_finished,
            preferences,
            save_preferences,
            check_for_updates,
            list_connections,
            save_connection,
            test_connection,
            parse_connection_url,
            preview_connection_imports,
            choose_connection_import_file,
            import_connections,
            discard_connection_import,
            delete_connection,
            list_connection_folders,
            save_connection_folder,
            delete_connection_folder,
            move_connection,
            connect_stored,
            disconnect,
            execute_query,
            execute_paged_query,
            fetch_result_page,
            count_query_rows,
            close_result,
            execute_script,
            execute_explain,
            cancel_query,
            list_history,
            delete_history_entry,
            clear_history,
            list_snippets,
            save_snippet,
            delete_snippet,
            rename_snippet,
            list_databases,
            open_database,
            list_schemas,
            list_tables,
            list_schema_objects,
            next_sequence_value,
            set_sequence_value,
            completion_data,
            global_search,
            dashboard,
            dashboard_activity,
            table_detail,
            browse_table_data,
            update_table_cell,
            insert_table_row,
            delete_table_row,
            choose_table_import_file,
            preview_table_import,
            run_table_import,
            create_schema,
            create_table,
            preview_alter_table,
            alter_table,
            create_sequence,
            save_view_definition,
            save_sequence_definition,
            index_definition,
            save_index_definition,
            create_trigger,
            function_definitions,
            validate_function_definition,
            save_function_definition,
            save_trigger_definition,
            run_routine,
            delete_routine,
            delete_trigger,
            erd,
            schema_diff,
            admin,
            replication_status,
            cancel_activity,
            terminate_session,
            list_cron_jobs,
            create_cron_job,
            update_cron_job,
            cron_job_runs,
            set_cron_job_active,
            delete_cron_job,
            list_extensions,
            install_extension,
            drop_extension,
            query_stats,
            reset_query_stats,
            run_table_maintenance,
            list_roles,
            create_role,
            update_role,
            delete_role,
            run_backup,
            choose_backup_output,
            choose_restore_input,
            run_restore,
            cancel_operation,
            github_status,
            connect_github,
            connect_github_token,
            disconnect_github,
            choose_programming_workspace,
            save_programming_file,
            list_programming_files,
            read_programming_file,
            github_repositories,
            select_github_repository,
            github_branches,
            github_file,
            github_commit_file,
            github_compare,
            github_create_pull_request,
            assistant_settings,
            save_assistant_settings,
            assistant_models,
            save_assistant_key,
            clear_assistant_key,
            assistant_history,
            clear_assistant_history,
            assistant_send
        ])
}

fn main() {
    builder()
        .run(tauri::generate_context!())
        .expect("error while running Draco Tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tauri_builder_registers_the_application_and_health_command() {
        let app = tauri::test::mock_builder()
            .manage(Application::new())
            .invoke_handler(tauri::generate_handler![health])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("Tauri builder should initialize");

        assert!(app.state::<Application>().health().ready);
    }

    #[test]
    fn failed_connections_say_why_without_leaking_details() {
        use draco_core::error::CoreError;
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        let view = connection_error(ApplicationError::Core(CoreError::Io(refused)));
        assert_eq!(
            (view.code, view.key),
            ("connection_failed", Some("error.connect.refused"))
        );
        let view = connection_error(ApplicationError::Core(CoreError::SshAuthentication(
            "someone".into(),
        )));
        assert_eq!(view.key, Some("error.connect.sshAuthentication"));
        assert!(!serde_json::to_string(&view).unwrap().contains("someone"));

        // Anything else keeps its usual envelope.
        let view = connection_error(ApplicationError::ConnectionNotFound("x".into()));
        assert_eq!(view.code, "connection_not_found");
        let view = connection_error(ApplicationError::Core(CoreError::Other("secret".into())));
        assert_eq!(view.code, "backend_error");
        assert!(!serde_json::to_string(&view).unwrap().contains("secret"));
    }

    #[test]
    fn backend_errors_are_not_serialized_to_ipc() {
        let error = CommandError::from(ApplicationError::Core(draco_core_error_for_test()));
        let json = serde_json::to_string(&error).expect("command error serializes");
        assert!(!json.contains("password"));
        assert!(!json.contains("postgres"));
    }

    #[test]
    fn capability_is_scoped_to_the_main_window_without_plugin_permissions() {
        let capability: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/default.json"))
                .expect("capability is valid JSON");
        assert_eq!(capability["windows"], serde_json::json!(["main"]));
        assert_eq!(
            capability["permissions"],
            serde_json::json!([
                "core:window:allow-close",
                "core:window:allow-maximize",
                "core:window:allow-minimize",
                "core:window:allow-start-dragging",
                "core:window:allow-toggle-maximize"
            ])
        );
    }

    #[test]
    fn csp_has_no_remote_resources_or_eval() {
        let config: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json"))
            .expect("Tauri config is valid JSON");
        let csp = config["app"]["security"]["csp"]
            .as_str()
            .expect("CSP is configured");
        assert!(!csp.contains("unsafe-eval"));
        assert!(!csp.contains("unsafe-inline"));
        assert!(!csp.contains("https://"));
        assert!(!csp.contains("*"));
        assert!(csp.contains("form-action 'none'"));
    }

    #[test]
    fn generic_errors_carry_catalog_keys_and_database_text_does_not() {
        let catalog = include_str!("../../frontend/dist/locales/en.js");
        let errors = [
            ApplicationError::ConnectionNotFound("id".to_string()),
            ApplicationError::ConnectionNotActive("id".to_string()),
            ApplicationError::Operation("detail".to_string()),
            ApplicationError::Core(draco_core_error_for_test()),
        ];
        for error in errors {
            let error = CommandError::from(error);
            let key = error.key.expect("generic errors carry a message key");
            assert!(
                catalog.contains(&format!("'{key}'")),
                "{key} is missing from en.js"
            );
        }
        assert!(catalog.contains("'error.file_picker_unavailable'"));

        let invalid =
            CommandError::from(ApplicationError::InvalidInput(draco_app::Validation::new(
                "validation.searchTermIsRequired",
                "Search term is required",
            )));
        let json = serde_json::to_value(&invalid).expect("command error serializes");
        assert_eq!(json["key"], "validation.searchTermIsRequired");
        assert!(
            json.get("params").is_none(),
            "empty params are not serialized"
        );

        let database = CommandError::from(ApplicationError::Core(
            draco_core::error::CoreError::Other("postgres detail".to_string()),
        ));
        let json = serde_json::to_value(&database).expect("command error serializes");
        assert!(json.get("params").is_none());
    }

    #[test]
    fn assistant_errors_keep_their_key_and_params() {
        let error = CommandError::from(ApplicationError::Assistant(
            draco_app::Validation::new("assistant.error.rejected", "rejected")
                .param("status", "500"),
        ));
        let json = serde_json::to_value(&error).expect("command error serializes");
        assert_eq!(json["code"], "assistant_error");
        assert_eq!(json["key"], "assistant.error.rejected");
        assert_eq!(json["params"]["status"], "500");
    }

    fn draco_core_error_for_test() -> draco_core::error::CoreError {
        draco_core::error::CoreError::Other("password=never-send-this".to_string())
    }
}

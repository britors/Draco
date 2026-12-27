//! Application services for Draco.
//!
//! This crate is the boundary between the UI and `draco-core`: callers work only with
//! serializable DTOs and use-case methods. Credentials are accepted only for the duration of a
//! connection attempt and are never part of a DTO or persisted by this layer.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use draco_core::assistant;
pub use draco_core::connection::ConnectionEnvironment;
use draco_core::connection::{
    database_session_id, split_session_id, validate_connection, DbConnection, DbConnectionDraft,
};
use draco_core::error::CoreError;
pub use draco_core::folders::ConnectionFolder;
use draco_core::folders::{FolderError, MAX_FOLDER_NAME};
use draco_core::github;
pub use draco_core::github::{GithubBranch, GithubConnection, GithubPullRequest, GithubRepository};
use draco_core::manager::{ConnectionManager, ConnectionStatus};
use draco_core::postgres::backup::{
    DumpFormat, DumpOptions, RestoreOptions, ToolConnection, ToolEvent,
};
use draco_core::postgres::cursor::QueryCursor;
pub use draco_core::postgres::notices::ServerNotice;
pub use draco_core::postgres::queries::{
    ReplicaRow, ReplicationSlotRow, ReplicationStatus, StandbyStatus,
};
use draco_core::postgres::{backup, queries, test_connection_with_ssh, PostgresDriver};
use draco_core::secrets;
use draco_core::store;
pub use draco_core::store::{AccentColor, AppTheme, GithubSettings};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch, Mutex};

mod connection_import;

pub use connection_import::{
    ConnectionImportCandidateView, ConnectionImportPreviewView, ConnectionImportResultView,
    ConnectionImportSource, ConnectionImportSourceView, ConnectionImportStatus,
    ParsedConnectionUrlView,
};
mod notifications;

pub use notifications::{FinishedOperation, OperationNotification, OperationOutcome};
mod table_import;

pub use table_import::{
    TableImportColumnView, TableImportFileView, TableImportFormat, TableImportInput,
    TableImportMappingInput, TableImportPreviewView, TableImportResultView, TableImportSourceInput,
};
mod schema_diff;

pub use schema_diff::{DiffObjectKind, DiffStatus, ObjectDiff, SchemaDiffInput, SchemaDiffView};

pub type SharedApplication = Arc<Application>;

#[derive(Debug, thiserror::Error)]
pub enum ApplicationError {
    #[error("invalid connection: {0}")]
    InvalidConnection(Validation),
    #[error("invalid input: {0}")]
    InvalidInput(Validation),
    #[error("connection not found: {0}")]
    ConnectionNotFound(String),
    #[error("connection is not active: {0}")]
    ConnectionNotActive(String),
    #[error("connection is read-only: {0}")]
    ReadOnly(String),
    #[error("assistant error: {0}")]
    Assistant(Validation),
    #[error("github error: {0}")]
    Github(String),
    #[error("operation error: {0}")]
    Operation(String),
    #[error(transparent)]
    Core(#[from] CoreError),
}

pub type Result<T> = std::result::Result<T, ApplicationError>;

/// A rejected input with a stable interface message key (see `frontend/dist/locales`), named
/// parameters for that message and the English text used as fallback and in logs. Parameter
/// values that start with `label.` are themselves catalog keys and are translated by the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Validation {
    pub key: &'static str,
    pub params: Vec<(&'static str, String)>,
    pub message: String,
}

impl Validation {
    pub fn new(key: &'static str, message: impl Into<String>) -> Self {
        Self {
            key,
            params: Vec::new(),
            message: message.into(),
        }
    }

    pub fn param(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.params.push((name, value.into()));
        self
    }

    /// Adds a `label` parameter that the interface translates, e.g. "Primary key column" becomes
    /// the catalog key `label.primaryKeyColumn`.
    fn label(self, label: &str) -> Self {
        let mut key = String::from("label.");
        for (index, word) in label.split_whitespace().enumerate() {
            let mut chars = word.chars();
            if let Some(first) = chars.next() {
                if index == 0 {
                    key.extend(first.to_lowercase());
                } else {
                    key.extend(first.to_uppercase());
                }
                key.extend(chars.flat_map(char::to_lowercase));
            }
        }
        self.param("label", key)
    }
}

impl std::fmt::Display for Validation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Error,
}

impl From<ConnectionStatus> for ConnectionState {
    fn from(status: ConnectionStatus) -> Self {
        match status {
            ConnectionStatus::Disconnected => Self::Disconnected,
            ConnectionStatus::Connecting => Self::Connecting,
            ConnectionStatus::Connected => Self::Connected,
            ConnectionStatus::Error => Self::Error,
        }
    }
}

/// Connection metadata safe to send to a UI. Passwords and passphrases are intentionally absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionView {
    pub id: String,
    /// The saved connection this session was opened from, when it is a session in another database.
    pub parent_id: Option<String>,
    pub label: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub ssl: bool,
    pub ssl_verify: bool,
    pub ssl_ca_path: Option<String>,
    pub ssh_enabled: bool,
    pub ssh_host: Option<String>,
    pub ssh_port: Option<u16>,
    pub ssh_user: Option<String>,
    pub ssh_key_path: Option<String>,
    pub ssh_jump_host: Option<String>,
    pub ssh_jump_port: Option<u16>,
    pub ssh_jump_user: Option<String>,
    pub ssh_jump_key_path: Option<String>,
    pub favorite: bool,
    pub folder_id: Option<String>,
    pub environment: Option<ConnectionEnvironment>,
    pub read_only: bool,
    pub state: ConnectionState,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionInput {
    pub id: Option<String>,
    pub label: String,
    pub host: String,
    pub port: u32,
    pub database: String,
    pub user: String,
    pub ssl: bool,
    #[serde(default)]
    pub ssl_verify: bool,
    #[serde(default)]
    pub ssl_ca_path: Option<String>,
    pub ssh_enabled: bool,
    pub ssh_host: Option<String>,
    pub ssh_port: Option<u16>,
    pub ssh_user: Option<String>,
    pub ssh_key_path: Option<String>,
    pub ssh_jump_host: Option<String>,
    pub ssh_jump_port: Option<u16>,
    pub ssh_jump_user: Option<String>,
    pub ssh_jump_key_path: Option<String>,
    pub favorite: bool,
    #[serde(default)]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub environment: Option<ConnectionEnvironment>,
    #[serde(default)]
    pub read_only: bool,
}

/// A database the connection's role may open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabaseView {
    pub name: String,
    /// The database the saved connection itself uses.
    pub current: bool,
    /// Connection id of the session in this database, valid once it is open.
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaView {
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ObjectKind {
    Table,
    View,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableView {
    pub name: String,
    pub kind: ObjectKind,
    pub estimated_rows: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SchemaObjectKind {
    Function,
    Procedure,
    Sequence,
    Trigger,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaObjectView {
    pub name: String,
    pub kind: SchemaObjectKind,
    pub detail: Option<String>,
    pub identity_arguments: Option<String>,
    pub parent_table: Option<String>,
    pub definition: Option<String>,
    /// True when PostgreSQL created this object as part of an extension rather than a user
    /// authoring it directly — the UI must not offer to delete these.
    pub is_extension: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionTableView {
    pub schema: String,
    pub name: String,
    pub kind: ObjectKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionColumnView {
    pub schema: String,
    pub table: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionFunctionView {
    pub schema: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CompletionDataView {
    pub schemas: Vec<String>,
    pub tables: Vec<CompletionTableView>,
    pub columns: Vec<CompletionColumnView>,
    pub functions: Vec<CompletionFunctionView>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchObjectKind {
    Table,
    View,
    Column,
    Function,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResultView {
    pub kind: SearchObjectKind,
    pub schema: String,
    pub table: Option<String>,
    pub name: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardView {
    pub dashboard: serde_json::Value,
    pub stats: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableDetailView {
    pub schema: String,
    pub table: String,
    pub detail: serde_json::Value,
    pub ddl: String,
    pub column_stats: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableCellInput {
    pub column: String,
    pub value_json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateTableCellInput {
    pub keys: Vec<TableCellInput>,
    pub column: String,
    pub value_json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InsertTableRowInput {
    pub values_json: String,
}

pub use draco_core::postgres::queries::{BrowseFilter, BrowseOperator, BrowseSort};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeleteTableRowInput {
    pub keys: Vec<TableCellInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowseTableView {
    pub columns: Vec<String>,
    pub column_types: Vec<String>,
    pub rows: Vec<BTreeMap<String, String>>,
    pub primary_key_columns: Vec<String>,
    pub total: i64,
    pub offset: u64,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableReferenceInput {
    pub schema: String,
    pub table: String,
    pub column: String,
    pub on_delete: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTableColumnInput {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    pub unique: bool,
    pub default: Option<String>,
    pub references: Option<TableReferenceInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTableInput {
    pub schema: String,
    pub table: String,
    pub columns: Vec<CreateTableColumnInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlterTableColumnInput {
    pub original_name: Option<String>,
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    pub default: Option<String>,
    pub removed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlterTableInput {
    pub new_table_name: String,
    pub columns: Vec<AlterTableColumnInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlterTablePreviewView {
    pub statements: Vec<String>,
    pub sql: String,
    pub destructive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerInput {
    pub name: String,
    pub table: String,
    pub timing: String,
    pub events: String,
    pub function: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionDefinitionView {
    pub ddl: String,
    pub args: String,
    pub oid: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErdView {
    pub schema: String,
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminView {
    pub activity: serde_json::Value,
    pub locks: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleView {
    pub name: String,
    pub superuser: bool,
    pub create_database: bool,
    pub create_role: bool,
    pub login: bool,
    pub connection_limit: i32,
    pub valid_until: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateRoleInput {
    pub name: String,
    pub login: bool,
    pub create_database: bool,
    pub create_role: bool,
    pub superuser: bool,
    pub connection_limit: i32,
    #[serde(default)]
    pub valid_until: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRoleInput {
    pub login: bool,
    pub create_database: bool,
    pub create_role: bool,
    pub superuser: bool,
    pub connection_limit: i32,
    pub valid_until: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronJobView {
    pub id: i64,
    pub name: Option<String>,
    pub schedule: String,
    pub command: String,
    pub database: Option<String>,
    pub username: Option<String>,
    pub active: bool,
    pub last_status: Option<String>,
    pub last_run: Option<String>,
    pub last_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronJobsView {
    pub installed: bool,
    pub jobs: Vec<CronJobView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronJobInput {
    pub name: Option<String>,
    pub schedule: String,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronJobRunView {
    pub id: i64,
    pub status: Option<String>,
    pub return_message: Option<String>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub duration_seconds: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionView {
    pub name: String,
    pub default_version: Option<String>,
    pub installed_version: Option<String>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionsView {
    pub installed: Vec<ExtensionView>,
    pub available: Vec<ExtensionView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryStatView {
    pub query: String,
    pub calls: i64,
    pub total_exec_ms: f64,
    pub mean_exec_ms: f64,
    pub rows: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryStatsView {
    pub installed: bool,
    pub queries: Vec<QueryStatView>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableMaintenanceOperation {
    Vacuum,
    Analyze,
    VacuumAnalyze,
    VacuumFull,
}

impl TableMaintenanceOperation {
    fn sql(self) -> &'static str {
        match self {
            Self::Vacuum => "VACUUM",
            Self::Analyze => "ANALYZE",
            Self::VacuumAnalyze => "VACUUM ANALYZE",
            Self::VacuumFull => "VACUUM FULL",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackupFormat {
    Plain,
    Custom,
    Directory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAuthorizationPurpose {
    Backup,
    Restore,
    /// A CSV/JSON file for the table import; previews reread it, the import consumes it.
    Import,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupOptionsInput {
    pub output: String,
    pub format: BackupFormat,
    pub compression: Option<u8>,
    #[serde(default)]
    pub schemas: Vec<String>,
    #[serde(default)]
    pub tables: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreOptionsInput {
    pub input: String,
    pub target_database: String,
    pub clean: bool,
    pub single_transaction: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResultView {
    pub operation_id: String,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub succeeded: bool,
    pub logs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantReplyView {
    pub text: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
    pub history: Vec<AssistantMessageView>,
}

/// A chat history entry as the interface shows it. Tool results carry only the tool output, never
/// the untrusted-data wrapper sent to the model; `tool_failed` marks a refused or failed tool call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssistantMessageView {
    pub role: assistant::AiRole,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_label: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub tool_failed: bool,
}

impl From<&assistant::AiMessage> for AssistantMessageView {
    fn from(message: &assistant::AiMessage) -> Self {
        let display = assistant::tool_result_display(message);
        Self {
            role: message.role,
            content: display
                .as_ref()
                .map_or_else(|| message.content.clone(), |tool| tool.output.clone()),
            tool_label: message.tool_label.clone(),
            tool_failed: display.is_some_and(|tool| tool.failed),
        }
    }
}

fn assistant_history_view(history: &[assistant::AiMessage]) -> Vec<AssistantMessageView> {
    history.iter().map(AssistantMessageView::from).collect()
}

/// Maps an Assistant failure to a stable interface key. Only fixed English text crosses the IPC
/// boundary: provider responses and transport errors may contain request details.
fn assistant_error(error: assistant::AssistantError) -> ApplicationError {
    use assistant::AssistantError as E;
    let validation = match error {
        E::Core(error) => return ApplicationError::Core(error),
        E::EmptyKey => Validation::new("assistant.error.emptyKey", "The API key cannot be empty"),
        E::MissingKey(provider) => Validation::new(
            "assistant.error.missingKey",
            format!("No API key is configured for {}", provider.label()),
        )
        .param("provider", provider.label()),
        E::CredentialStore(_) => Validation::new(
            "assistant.error.credentialStore",
            "The system credential store is unavailable",
        ),
        E::Rejected(401 | 403) => Validation::new(
            "assistant.error.unauthorized",
            "The AI provider rejected the API key",
        ),
        E::Rejected(429) => Validation::new(
            "assistant.error.rateLimited",
            "The AI provider is rate limiting requests",
        ),
        E::Rejected(status) => Validation::new(
            "assistant.error.rejected",
            format!("The AI provider rejected the request (HTTP {status})"),
        )
        .param("status", status.to_string()),
        E::NoModels => Validation::new(
            "assistant.error.noModels",
            "The AI provider returned no compatible models",
        ),
        E::InvalidBaseUrl => Validation::new(
            "assistant.error.invalidBaseUrl",
            "Enter the provider URL as http:// or https:// without credentials, query or fragment",
        ),
        E::InsecureBaseUrl => Validation::new(
            "assistant.error.insecureBaseUrl",
            "Use https:// for this provider; plain http:// is only allowed for localhost",
        ),
        E::Http(_) => Validation::new("assistant.error.network", "Could not reach the AI provider"),
        E::Json(_) => Validation::new(
            "assistant.error.invalidResponse",
            "The AI provider sent an invalid response",
        ),
        E::Message(_) => Validation::new(
            "error.operation_error",
            "The requested operation could not be completed",
        ),
    };
    ApplicationError::Assistant(validation)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<serde_json::Map<String, serde_json::Value>>,
    pub duration_ms: u64,
    /// Rows the statement returned; more than `rows.len()` when the result was cut.
    pub total_rows: u64,
    /// The SQL left a transaction open, so its changes were rolled back.
    pub rolled_back: bool,
    /// Type of each column; empty when unknown, as for scripts.
    pub column_types: Vec<String>,
    /// What the server said while the SQL ran (`RAISE NOTICE`, warnings).
    pub notices: Vec<ServerNotice>,
    /// Identifies the open result when only its first page came; `fetch_result_page` reads on.
    /// `total_rows` is then just what was read so far.
    pub cursor: Option<String>,
}

/// More rows of an open result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResultPage {
    pub rows: Vec<serde_json::Map<String, serde_json::Value>>,
    pub has_more: bool,
}

/// Rows the editor shows at first and adds on each scroll.
pub const RESULT_PAGE_ROWS: usize = 50;

/// Most rows of one page, as when copying or exporting.
const MAX_PAGE_ROWS: usize = 10_000;

/// An open result keeps a transaction on the server, which holds back vacuum and schema changes,
/// so it is closed after this long without being read.
const RESULT_IDLE_LIMIT: Duration = Duration::from_secs(300);

struct OpenResult {
    token: String,
    connection_id: String,
    /// Absent while a page is being read.
    cursor: Option<QueryCursor>,
    used: Instant,
}

/// The editor shows one result at a time, so at most one is open.
type OpenResultSlot = Arc<Mutex<Option<OpenResult>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecutionMode {
    Query,
    Paged,
    Script,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryView {
    pub id: String,
    pub sql: String,
    pub conn_id: String,
    pub conn_label: String,
    pub timestamp: i64,
    pub duration_ms: i64,
    pub row_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnippetInput {
    pub name: String,
    pub sql: String,
    pub conn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnippetView {
    pub id: String,
    pub name: String,
    pub sql: String,
    pub created_at: i64,
    pub conn_id: Option<String>,
    pub conn_label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Health {
    pub service: String,
    pub ready: bool,
    /// Updates come from the Flatpak store, so the UI hides the GitHub release check.
    pub updates_managed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreferencesView {
    pub version: String,
    pub theme: AppTheme,
    pub accent: AccentColor,
    pub check_updates_on_startup: bool,
    pub programming_workspace: Option<String>,
    #[serde(default = "default_true")]
    pub notify_long_operations: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatusView {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
}

/// Shared application state. The UI owns an `Arc<Application>` and never needs to know how the
/// core manager or local storage is implemented.
pub struct Application {
    manager: Mutex<ConnectionManager>,
    operations: Mutex<HashMap<String, watch::Sender<bool>>>,
    authorized_files: Mutex<HashMap<String, (FileAuthorizationPurpose, Instant)>>,
    pending_import: Mutex<Option<connection_import::PendingImport>>,
    open_result: OpenResultSlot,
}

impl Application {
    pub fn new() -> Self {
        let mut manager = ConnectionManager::new();
        manager.sync_connections(store::list_connections());
        Self {
            manager: Mutex::new(manager),
            operations: Mutex::new(HashMap::new()),
            authorized_files: Mutex::new(HashMap::new()),
            pending_import: Mutex::new(None),
            open_result: OpenResultSlot::default(),
        }
    }

    pub fn shared() -> SharedApplication {
        Arc::new(Self::new())
    }

    pub fn health(&self) -> Health {
        Health {
            service: "draco-app".to_string(),
            ready: true,
            updates_managed: draco_core::updates::updates_managed_by_flatpak(),
        }
    }

    pub fn preferences(&self) -> PreferencesView {
        let settings = store::get_settings();
        PreferencesView {
            version: env!("CARGO_PKG_VERSION").to_string(),
            theme: settings.theme,
            accent: settings.accent,
            check_updates_on_startup: settings.check_updates_on_startup,
            programming_workspace: settings.programming_workspace,
            notify_long_operations: settings.notify_long_operations,
        }
    }

    pub fn save_preferences(&self, preferences: PreferencesView) -> Result<PreferencesView> {
        let saved = store::patch_settings(|settings| {
            settings.theme = preferences.theme;
            settings.accent = preferences.accent;
            settings.check_updates_on_startup = preferences.check_updates_on_startup;
            settings.programming_workspace = preferences.programming_workspace.clone();
            settings.notify_long_operations = preferences.notify_long_operations;
        })?;
        Ok(PreferencesView {
            version: env!("CARGO_PKG_VERSION").to_string(),
            theme: saved.theme,
            accent: saved.accent,
            check_updates_on_startup: saved.check_updates_on_startup,
            programming_workspace: saved.programming_workspace,
            notify_long_operations: saved.notify_long_operations,
        })
    }

    pub async fn check_for_updates(&self) -> Result<UpdateStatusView> {
        let release = draco_core::updates::latest_release().await?;
        let latest_version = release.tag_name.trim_start_matches(['v', 'V']).to_string();
        Ok(UpdateStatusView {
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            update_available: is_newer_version(&latest_version, env!("CARGO_PKG_VERSION")),
            latest_version,
            release_url: release.html_url,
        })
    }

    pub async fn list_connections(&self) -> Result<Vec<ConnectionView>> {
        store::check_connections()?;
        let manager = self.manager.lock().await;
        Ok(store::list_connections()
            .into_iter()
            .flat_map(|conn| {
                let sessions = manager.database_sessions(&conn.id);
                std::iter::once(conn).chain(sessions)
            })
            .map(|conn| self.view_for(&manager, conn))
            .collect())
    }

    pub fn list_connection_folders(&self) -> Result<Vec<ConnectionFolder>> {
        Ok(store::list_folders()?)
    }

    /// Creates a folder (no `id`), or renames and moves an existing one. Without `parent_id` it is
    /// at the top level.
    pub async fn save_connection_folder(
        &self,
        id: Option<&str>,
        name: &str,
        parent_id: Option<&str>,
    ) -> Result<ConnectionFolder> {
        // The manager lock keeps two changes from overwriting each other's file.
        let _manager = self.manager.lock().await;
        store::save_folder(id, name, parent_id)?.map_err(folder_error)
    }

    /// Deletes a folder; its connections and subfolders move to the folder above.
    pub async fn delete_connection_folder(&self, id: &str) -> Result<()> {
        let mut manager = self.manager.lock().await;
        store::delete_folder(id)?.map_err(folder_error)?;
        manager.sync_connections(store::list_connections());
        Ok(())
    }

    /// Lists a connection in another folder, or at the top level. Its session stays open.
    pub async fn move_connection(&self, id: &str, folder_id: Option<&str>) -> Result<()> {
        let mut manager = self.manager.lock().await;
        store::move_connection(id, folder_id)?.map_err(|error| match error {
            FolderError::ConnectionNotFound => ApplicationError::ConnectionNotFound(id.to_string()),
            other => folder_error(other),
        })?;
        manager.sync_connections(store::list_connections());
        Ok(())
    }

    /// Databases of the server that the connection's role may open. `id` may be the saved
    /// connection or one of its database sessions.
    pub async fn list_databases(&self, id: &str) -> Result<Vec<DatabaseView>> {
        let (driver, conn) = self.connected_context(split_session_id(id).0).await?;
        Ok(queries::get_accessible_databases(&driver)
            .await?
            .into_iter()
            .map(|name| {
                let current = name == conn.database;
                DatabaseView {
                    session_id: if current {
                        conn.id.clone()
                    } else {
                        database_session_id(&conn.id, &name)
                    },
                    current,
                    name,
                }
            })
            .collect())
    }

    /// Opens a session in another database of a connected connection, with the same credentials
    /// and SSH tunnel. An open one is returned as is.
    pub async fn open_database(&self, id: &str, database: &str) -> Result<ConnectionView> {
        let connection_id = split_session_id(id).0;
        let target = self
            .list_databases(connection_id)
            .await?
            .into_iter()
            .find(|view| view.name == database)
            .ok_or_else(|| {
                ApplicationError::ConnectionNotFound(database_session_id(connection_id, database))
            })?;
        if let Ok((_, conn)) = self.connected_context(&target.session_id).await {
            let manager = self.manager.lock().await;
            return Ok(self.view_for(&manager, conn));
        }
        let (parent, conn) = self.connected_context(connection_id).await?;
        let conn = conn.for_database(database);
        let password = secrets::get_password(connection_id).await?;
        let driver = parent.connect_database(&conn, &password).await?;
        let mut manager = self.manager.lock().await;
        if !manager.add_database_session(conn.clone(), driver) {
            return Err(ApplicationError::ConnectionNotActive(
                connection_id.to_string(),
            ));
        }
        Ok(self.view_for(&manager, conn))
    }

    pub async fn save_connection(&self, input: ConnectionInput) -> Result<ConnectionView> {
        validate_input(&input)?;

        let conn = input.into_core();
        let saved = store::save_connection(conn)?;
        let mut manager = self.manager.lock().await;
        manager.sync_connections(store::list_connections());
        Ok(self.view_for(&manager, saved))
    }

    /// Saves metadata and, when provided, updates credentials in the system Secret Service.
    /// `None` deliberately means "keep the existing secret" when editing a connection.
    pub async fn save_connection_with_secrets(
        &self,
        input: ConnectionInput,
        password: Option<&str>,
        ssh_password: Option<&str>,
        jump_password: Option<&str>,
    ) -> Result<ConnectionView> {
        let view = self.save_connection(input).await?;
        if let Some(password) = password {
            secrets::store_password(&view.id, password).await?;
        }
        if view.ssh_enabled {
            if let Some(password) = ssh_password {
                secrets::store_ssh_password(&view.id, password).await?;
            }
            if view.ssh_jump_host.is_some() {
                if let Some(password) = jump_password {
                    secrets::store_jump_ssh_password(&view.id, password).await?;
                }
            }
        }
        Ok(view)
    }

    /// Tests a draft before it is persisted. Missing credentials are read from the Secret
    /// Service only for an existing connection, which supports a password-free reconnect test.
    pub async fn test_connection(
        &self,
        input: &ConnectionInput,
        password: Option<&str>,
        ssh_password: Option<&str>,
        jump_password: Option<&str>,
    ) -> Result<()> {
        validate_input(input)?;
        let conn = input.clone().into_core();
        let password = match password {
            Some(password) => password.to_string(),
            None => secrets::get_password(&conn.id).await?,
        };
        let ssh_password = if conn.ssh_enabled {
            Some(match ssh_password {
                Some(password) => password.to_string(),
                None => secrets::get_ssh_password(&conn.id).await?,
            })
        } else {
            None
        };
        let jump_password = if conn.ssh_jump_host.is_some() {
            Some(match jump_password {
                Some(password) => password.to_string(),
                None => secrets::get_jump_ssh_password(&conn.id).await?,
            })
        } else {
            None
        };
        test_connection_with_ssh(
            &conn,
            &password,
            ssh_password.as_deref(),
            jump_password.as_deref(),
        )
        .await?;
        Ok(())
    }

    pub async fn delete_connection(&self, id: &str) -> Result<()> {
        if split_session_id(id).1.is_some() {
            return Err(ApplicationError::ConnectionNotFound(id.to_string()));
        }
        {
            let mut manager = self.manager.lock().await;
            if manager.get(id).is_none() {
                return Err(ApplicationError::ConnectionNotFound(id.to_string()));
            }
            manager.disconnect(id).await;
        }
        store::delete_connection(id)?;
        secrets::remove_password(id).await?;
        secrets::remove_ssh_password(id).await?;
        secrets::remove_jump_ssh_password(id).await?;
        let mut manager = self.manager.lock().await;
        manager.sync_connections(store::list_connections());
        Ok(())
    }

    /// The password and optional SSH secrets are not retained after this call returns.
    pub async fn connect(
        &self,
        id: &str,
        password: &str,
        statement_timeout_ms: u32,
        ssh_password: Option<&str>,
        jump_password: Option<&str>,
    ) -> Result<ConnectionView> {
        let mut manager = self.manager.lock().await;
        if manager.get(id).is_none() {
            return Err(ApplicationError::ConnectionNotFound(id.to_string()));
        }
        manager
            .connect(
                id,
                password,
                statement_timeout_ms,
                ssh_password,
                jump_password,
            )
            .await?;
        let conn = manager
            .get(id)
            .map(|managed| managed.conn.clone())
            .ok_or_else(|| ApplicationError::ConnectionNotFound(id.to_string()))?;
        Ok(self.view_for(&manager, conn))
    }

    /// Connects using credentials held by the system Secret Service. The UI never receives or
    /// sends these values; they exist only in this backend call's stack frame.
    pub async fn connect_stored(
        &self,
        id: &str,
        statement_timeout_ms: u32,
    ) -> Result<ConnectionView> {
        if let (connection_id, Some(database)) = split_session_id(id) {
            return self.open_database(connection_id, database).await;
        }
        let (ssh_enabled, has_jump_host) = {
            let manager = self.manager.lock().await;
            let managed = manager
                .get(id)
                .ok_or_else(|| ApplicationError::ConnectionNotFound(id.to_string()))?;
            (
                managed.conn.ssh_enabled,
                managed.conn.ssh_jump_host.is_some(),
            )
        };
        let password = secrets::get_password(id).await?;
        let ssh_password = if ssh_enabled {
            Some(secrets::get_ssh_password(id).await?)
        } else {
            None
        };
        let jump_password = if has_jump_host {
            Some(secrets::get_jump_ssh_password(id).await?)
        } else {
            None
        };
        self.connect(
            id,
            &password,
            statement_timeout_ms,
            ssh_password.as_deref(),
            jump_password.as_deref(),
        )
        .await
    }

    pub async fn disconnect(&self, id: &str) -> Result<()> {
        let mut manager = self.manager.lock().await;
        if manager.get(id).is_none() {
            return Err(ApplicationError::ConnectionNotFound(id.to_string()));
        }
        manager.disconnect(id).await;
        drop(manager);
        // Its session is not in the pool, so closing the pool does not reach it.
        let mut slot = self.open_result.lock().await;
        if slot.as_ref().is_some_and(|open| {
            open.connection_id == id || split_session_id(&open.connection_id).0 == id
        }) {
            slot.take();
        }
        Ok(())
    }

    pub async fn execute_query(&self, id: &str, sql: &str) -> Result<QueryResult> {
        self.execute(id, sql, ExecutionMode::Query, None).await
    }

    pub async fn execute_script(&self, id: &str, sql: &str) -> Result<QueryResult> {
        self.execute(id, sql, ExecutionMode::Script, None).await
    }

    /// Executes one query under an explicit operation ID so a concurrent UI command can cancel
    /// exactly this logical operation. The legacy `execute_query` method remains available for
    /// non-interactive callers that do not need cancellation.
    pub async fn execute_query_with_operation(
        &self,
        id: &str,
        operation_id: &str,
        sql: &str,
    ) -> Result<QueryResult> {
        self.execute(id, sql, ExecutionMode::Query, Some(operation_id))
            .await
    }

    /// Like `execute_query_with_operation`, but a plain query returns only its first
    /// `RESULT_PAGE_ROWS` rows and stays open for `fetch_result_page`. It replaces the result that
    /// was open before.
    pub async fn execute_paged_query(
        &self,
        id: &str,
        operation_id: &str,
        sql: &str,
    ) -> Result<QueryResult> {
        self.open_result.lock().await.take();
        self.execute(id, sql, ExecutionMode::Paged, Some(operation_id))
            .await
    }

    /// Reads the next rows of an open result, which closes by itself at the end or on an error.
    pub async fn fetch_result_page(&self, token: &str, limit: usize) -> Result<ResultPage> {
        let limit = limit.clamp(1, MAX_PAGE_ROWS);
        let closed = || {
            ApplicationError::InvalidInput(Validation::new(
                "validation.resultClosed",
                "This result is no longer open; run the query again to load more rows",
            ))
        };
        let mut cursor = {
            let mut slot = self.open_result.lock().await;
            slot.as_mut()
                .filter(|open| open.token == token)
                .and_then(|open| open.cursor.take())
                .ok_or_else(closed)?
        };
        // The lock is free while reading, so running another query does not wait for this page.
        let page = queries::fetch_result(&mut cursor, limit).await;
        let mut slot = self.open_result.lock().await;
        let current = slot.as_mut().filter(|open| open.token == token);
        let has_more = matches!(&page, Ok(rows) if rows.len() == limit);
        match current {
            Some(open) if has_more => {
                open.cursor = Some(cursor);
                open.used = Instant::now();
            }
            current => {
                if current.is_some() {
                    *slot = None;
                }
                drop(slot);
                cursor.close().await;
            }
        }
        Ok(ResultPage {
            rows: page?,
            has_more,
        })
    }

    /// Closes an open result. One already closed or replaced is not an error.
    pub async fn close_result(&self, token: &str) {
        let open = {
            let mut slot = self.open_result.lock().await;
            if slot.as_ref().is_some_and(|open| open.token == token) {
                slot.take()
            } else {
                None
            }
        };
        if let Some(cursor) = open.and_then(|open| open.cursor) {
            cursor.close().await;
        }
    }

    /// Total rows of a query, counted by the server in a separate session.
    pub async fn count_query_rows(&self, id: &str, operation_id: &str, sql: &str) -> Result<i64> {
        let (driver, _) = self.connected_driver(id).await?;
        let cancel_rx = self.register_operation(operation_id).await?;
        let count = driver.count_rows(sql, cancel_rx).await;
        self.finish_operation(operation_id).await;
        Ok(count?)
    }

    /// Keeps the rest of a result for `fetch_result_page` until it stays idle for too long.
    async fn keep_result_open(&self, token: &str, connection_id: &str, cursor: QueryCursor) {
        *self.open_result.lock().await = Some(OpenResult {
            token: token.to_string(),
            connection_id: connection_id.to_string(),
            cursor: Some(cursor),
            used: Instant::now(),
        });
        let slot = Arc::downgrade(&self.open_result);
        let token = token.to_string();
        tokio::spawn(async move {
            let mut wait = RESULT_IDLE_LIMIT;
            loop {
                tokio::time::sleep(wait).await;
                let Some(slot) = slot.upgrade() else { return };
                let mut slot = slot.lock().await;
                let Some(open) = slot.as_ref().filter(|open| open.token == token) else {
                    return;
                };
                let idle = open.used.elapsed();
                if open.cursor.is_some() && idle >= RESULT_IDLE_LIMIT {
                    let expired = slot.take().and_then(|open| open.cursor);
                    drop(slot);
                    if let Some(cursor) = expired {
                        cursor.close().await;
                    }
                    return;
                }
                wait = RESULT_IDLE_LIMIT
                    .saturating_sub(idle)
                    .max(Duration::from_secs(1));
            }
        });
    }

    /// Same operation-aware contract as `execute_query_with_operation`, for multi-statement
    /// scripts.
    pub async fn execute_script_with_operation(
        &self,
        id: &str,
        operation_id: &str,
        sql: &str,
    ) -> Result<QueryResult> {
        self.execute(id, sql, ExecutionMode::Script, Some(operation_id))
            .await
    }

    pub async fn execute_explain(&self, id: &str, sql: &str) -> Result<QueryResult> {
        self.explain(id, sql, None).await
    }

    pub async fn execute_explain_with_operation(
        &self,
        id: &str,
        operation_id: &str,
        sql: &str,
    ) -> Result<QueryResult> {
        self.explain(id, sql, Some(operation_id)).await
    }

    pub async fn cancel_query(&self, id: &str) -> Result<()> {
        let (driver, _) = self.connected_driver(id).await?;
        driver.cancel_active().await?;
        Ok(())
    }

    /// Cancels an operation registered by an operation-aware query, backup, or restore call.
    pub async fn cancel_query_operation(&self, operation_id: &str) -> Result<()> {
        self.cancel_operation(operation_id).await
    }

    pub fn list_history(&self) -> Vec<HistoryView> {
        store::list_history()
            .into_iter()
            .map(history_view)
            .collect()
    }

    pub fn delete_history_entry(&self, id: &str) -> Result<()> {
        store::delete_history_entry(id)?;
        Ok(())
    }

    pub fn clear_history(&self) -> Result<()> {
        store::clear_history()?;
        Ok(())
    }

    pub fn list_snippets(&self) -> Vec<SnippetView> {
        store::list_snippets()
            .into_iter()
            .map(snippet_view)
            .collect()
    }

    pub fn save_snippet(&self, input: SnippetInput) -> Result<SnippetView> {
        let name = validate_snippet_name(&input.name)?;
        if input.sql.trim().is_empty() {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.snippetSqlMustNotBeEmpty",
                "Snippet SQL must not be empty",
            )));
        }
        let conn_label = input
            .conn_id
            .as_deref()
            .and_then(store::get_connection)
            .map(|connection| connection.label);
        let saved = store::save_snippet(store::Snippet {
            id: String::new(),
            name,
            sql: input.sql,
            created_at: 0,
            conn_id: input.conn_id,
            conn_label,
        })?;
        Ok(snippet_view(saved))
    }

    pub fn delete_snippet(&self, id: &str) -> Result<()> {
        store::delete_snippet(id)?;
        Ok(())
    }

    pub fn rename_snippet(&self, id: &str, name: &str) -> Result<()> {
        if id.trim().is_empty() {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.snippetIdIsRequired",
                "Snippet id is required",
            )));
        }
        let name = validate_snippet_name(name)?;
        if !store::list_snippets()
            .iter()
            .any(|snippet| snippet.id == id)
        {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.snippetNotFound",
                "Snippet not found",
            )));
        }
        store::rename_snippet(id, &name)?;
        Ok(())
    }

    pub async fn list_schemas(&self, id: &str) -> Result<Vec<SchemaView>> {
        let (driver, _) = self.connected_driver(id).await?;
        Ok(queries::get_schemas(&driver)
            .await?
            .into_iter()
            .map(|schema| SchemaView { name: schema.name })
            .collect())
    }

    pub async fn list_tables(&self, id: &str, schema: &str) -> Result<Vec<TableView>> {
        let (driver, _) = self.connected_driver(id).await?;
        let (tables, estimates) = tokio::join!(
            queries::get_tables(&driver, schema),
            queries::get_table_estimates(&driver, schema),
        );
        let estimates = estimates?.into_iter().collect::<HashMap<_, _>>();
        Ok(tables?
            .into_iter()
            .map(|table| {
                let name = table.name;
                TableView {
                    estimated_rows: estimates.get(&name).copied().unwrap_or_default(),
                    name,
                    kind: match table.kind {
                        queries::TableKind::Table => ObjectKind::Table,
                        queries::TableKind::View => ObjectKind::View,
                    },
                }
            })
            .collect())
    }

    pub async fn list_schema_objects(
        &self,
        id: &str,
        schema: &str,
    ) -> Result<Vec<SchemaObjectView>> {
        let (driver, _) = self.connected_driver(id).await?;
        let (functions, sequences, triggers) = tokio::join!(
            queries::get_functions(&driver, schema),
            queries::get_sequences(&driver, schema),
            queries::get_triggers(&driver, schema),
        );
        let mut objects = functions?
            .into_iter()
            .map(|routine| SchemaObjectView {
                name: routine.name,
                kind: match routine.kind {
                    queries::RoutineKind::Function => SchemaObjectKind::Function,
                    queries::RoutineKind::Procedure => SchemaObjectKind::Procedure,
                },
                detail: Some(match routine.kind {
                    queries::RoutineKind::Function => {
                        format!("({}) → {}", routine.identity_arguments, routine.return_type)
                    }
                    queries::RoutineKind::Procedure => {
                        format!("({})", routine.identity_arguments)
                    }
                }),
                identity_arguments: Some(routine.identity_arguments),
                parent_table: None,
                definition: None,
                is_extension: routine.is_extension,
            })
            .collect::<Vec<_>>();
        objects.extend(sequences?.into_iter().map(|sequence| SchemaObjectView {
            name: sequence.name,
            kind: SchemaObjectKind::Sequence,
            detail: Some(sequence.detail),
            identity_arguments: None,
            parent_table: None,
            definition: Some(sequence.definition),
            is_extension: false,
        }));
        objects.extend(triggers?.into_iter().map(|trigger| SchemaObjectView {
            name: trigger.name,
            kind: SchemaObjectKind::Trigger,
            detail: Some(format!("on {}", trigger.table)),
            identity_arguments: None,
            parent_table: Some(trigger.table),
            definition: Some(trigger.definition),
            is_extension: trigger.is_extension,
        }));
        Ok(objects)
    }

    pub async fn next_sequence_value(&self, id: &str, schema: &str, name: &str) -> Result<String> {
        validate_schema_object_name(schema, "Schema")?;
        validate_schema_object_name(name, "Sequence")?;
        let (driver, _) = self.writable_driver(id).await?;
        Ok(queries::seq_next_val(&driver, schema, name).await?)
    }

    pub async fn set_sequence_value(
        &self,
        id: &str,
        schema: &str,
        name: &str,
        value: &str,
    ) -> Result<()> {
        validate_schema_object_name(schema, "Schema")?;
        validate_schema_object_name(name, "Sequence")?;
        let value = value.trim().parse::<i64>().map_err(|_| {
            ApplicationError::InvalidInput(Validation::new(
                "validation.sequenceValueMustBeASigned",
                "Sequence value must be a signed 64-bit integer",
            ))
        })?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::seq_set_val(&driver, schema, name, value).await?;
        Ok(())
    }

    /// Whole-database completion data (schemas, tables, columns, functions) for the SQL editor's
    /// autocomplete. One round trip per connection; the frontend caches the result.
    pub async fn completion_data(&self, id: &str) -> Result<CompletionDataView> {
        let (driver, _) = self.connected_driver(id).await?;
        let data = queries::get_completion_data(&driver).await?;
        Ok(CompletionDataView {
            schemas: data.schemas,
            tables: data
                .tables
                .into_iter()
                .map(|table| CompletionTableView {
                    schema: table.schema,
                    name: table.name,
                    kind: match table.kind {
                        queries::TableKind::Table => ObjectKind::Table,
                        queries::TableKind::View => ObjectKind::View,
                    },
                })
                .collect(),
            columns: data
                .columns
                .into_iter()
                .map(|column| CompletionColumnView {
                    schema: column.schema,
                    table: column.table,
                    name: column.name,
                })
                .collect(),
            functions: data
                .functions
                .into_iter()
                .map(|function| CompletionFunctionView {
                    schema: function.schema,
                    name: function.name,
                })
                .collect(),
        })
    }

    pub async fn global_search(&self, id: &str, term: &str) -> Result<Vec<SearchResultView>> {
        let term = term.trim();
        if term.is_empty() {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.searchTermIsRequired",
                "Search term is required",
            )));
        }
        let (driver, _) = self.connected_driver(id).await?;
        Ok(queries::global_search(&driver, term)
            .await?
            .into_iter()
            .map(|result| SearchResultView {
                kind: match result.kind {
                    queries::SearchKind::Table => SearchObjectKind::Table,
                    queries::SearchKind::View => SearchObjectKind::View,
                    queries::SearchKind::Column => SearchObjectKind::Column,
                    queries::SearchKind::Function => SearchObjectKind::Function,
                },
                schema: result.schema,
                table: result.table,
                name: result.name,
                detail: result.detail,
            })
            .collect())
    }

    pub async fn dashboard(&self, id: &str) -> Result<DashboardView> {
        let (driver, _) = self.connected_driver(id).await?;
        let (dashboard, stats) = tokio::join!(
            queries::get_dashboard(&driver),
            queries::get_db_stats(&driver),
        );
        Ok(DashboardView {
            dashboard: serde_json::to_value(dashboard?).unwrap_or(serde_json::Value::Null),
            stats: serde_json::to_value(stats?).unwrap_or(serde_json::Value::Null),
        })
    }

    pub async fn dashboard_activity(&self, id: &str) -> Result<queries::DashboardActivity> {
        let (driver, _) = self.connected_driver(id).await?;
        Ok(queries::get_dashboard_activity(&driver).await?)
    }

    pub async fn table_detail(
        &self,
        id: &str,
        schema: &str,
        table: &str,
    ) -> Result<TableDetailView> {
        let (driver, _) = self.connected_driver(id).await?;
        let (detail, ddl, column_stats) = tokio::join!(
            queries::get_table_detail(&driver, schema, table),
            queries::get_table_ddl(&driver, schema, table),
            queries::get_column_stats(&driver, schema, table),
        );
        Ok(TableDetailView {
            schema: schema.to_string(),
            table: table.to_string(),
            detail: serde_json::to_value(detail?).unwrap_or(serde_json::Value::Null),
            ddl: ddl?,
            column_stats: serde_json::to_value(column_stats?).unwrap_or(serde_json::Value::Null),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn browse_table_data(
        &self,
        id: &str,
        schema: &str,
        table: &str,
        offset: u64,
        limit: u32,
        sort: Option<BrowseSort>,
        filters: Vec<BrowseFilter>,
    ) -> Result<BrowseTableView> {
        validate_table_name(schema, table)?;
        if !(1..=200).contains(&limit) {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.tablePageSizeMustBeBetween",
                "Table page size must be between 1 and 200",
            )));
        }
        let offset_i64 = i64::try_from(offset).map_err(|_| {
            ApplicationError::InvalidInput(Validation::new(
                "validation.tablePageOffsetIsTooLarge",
                "Table page offset is too large",
            ))
        })?;
        let (driver, _) = self.connected_driver(id).await?;
        let metadata = table_edit_metadata(&driver, schema, table).await?;
        if let Some(sort) = &sort {
            validate_table_column(&sort.column, &metadata.columns)?;
        }
        for filter in &filters {
            validate_table_column(&filter.column, &metadata.columns)?;
        }
        let result = queries::browse_table_page(
            &driver,
            schema,
            table,
            offset_i64,
            i64::from(limit),
            &metadata.primary_keys,
            sort.as_ref(),
            &filters,
        )
        .await
        .map_err(browse_error)?;
        Ok(BrowseTableView {
            columns: result.columns,
            column_types: result.column_types,
            rows: result.rows,
            primary_key_columns: metadata.primary_keys,
            total: result.total,
            offset,
            limit,
        })
    }

    pub async fn update_table_cell(
        &self,
        id: &str,
        schema: &str,
        table: &str,
        input: UpdateTableCellInput,
    ) -> Result<()> {
        validate_table_name(schema, table)?;
        let (driver, _) = self.writable_driver(id).await?;
        let metadata = table_edit_metadata(&driver, schema, table).await?;
        let keys = validate_row_keys(input.keys, &metadata.primary_keys)?;
        validate_table_column(&input.column, &metadata.columns)?;
        let value = parse_json_value(&input.value_json)?;
        queries::update_table_row_json(&driver, schema, table, &keys, &input.column, &value)
            .await?;
        Ok(())
    }

    pub async fn insert_table_row(
        &self,
        id: &str,
        schema: &str,
        table: &str,
        input: InsertTableRowInput,
    ) -> Result<()> {
        validate_table_name(schema, table)?;
        let (driver, _) = self.writable_driver(id).await?;
        let metadata = table_edit_metadata(&driver, schema, table).await?;
        let values = parse_table_row(&input.values_json, &metadata.columns)?;
        queries::insert_table_row_json(&driver, schema, table, &values).await?;
        Ok(())
    }

    pub async fn delete_table_row(
        &self,
        id: &str,
        schema: &str,
        table: &str,
        input: DeleteTableRowInput,
    ) -> Result<()> {
        validate_table_name(schema, table)?;
        let (driver, _) = self.writable_driver(id).await?;
        let metadata = table_edit_metadata(&driver, schema, table).await?;
        let keys = validate_row_keys(input.keys, &metadata.primary_keys)?;
        queries::delete_table_row_json(&driver, schema, table, &keys).await?;
        Ok(())
    }

    pub async fn create_schema(&self, id: &str, schema: &str) -> Result<()> {
        validate_schema_object_name(schema, "Schema")?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::create_schema(&driver, schema).await?;
        Ok(())
    }

    pub async fn create_table(&self, id: &str, input: CreateTableInput) -> Result<()> {
        validate_table_name(&input.schema, &input.table)?;
        if input.columns.is_empty() || input.columns.len() > 512 {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.aTableRequiresBetween1And",
                "A table requires between 1 and 512 columns",
            )));
        }
        let columns = input
            .columns
            .into_iter()
            .map(new_table_column)
            .collect::<Result<Vec<_>>>()?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::create_table(&driver, &input.schema, &input.table, &columns).await?;
        Ok(())
    }

    pub async fn preview_alter_table(
        &self,
        id: &str,
        schema: &str,
        table: &str,
        input: AlterTableInput,
    ) -> Result<AlterTablePreviewView> {
        validate_table_name(schema, table)?;
        let (driver, _) = self.connected_driver(id).await?;
        let detail = queries::get_table_detail(&driver, schema, table).await?;
        build_alter_table_preview(schema, table, input, &detail)
    }

    pub async fn alter_table(
        &self,
        id: &str,
        schema: &str,
        table: &str,
        input: AlterTableInput,
    ) -> Result<()> {
        validate_table_name(schema, table)?;
        let (driver, _) = self.writable_driver(id).await?;
        let detail = queries::get_table_detail(&driver, schema, table).await?;
        let preview = build_alter_table_preview(schema, table, input, &detail)?;
        queries::alter_table(&driver, &preview.statements).await?;
        Ok(())
    }

    pub async fn create_sequence(&self, id: &str, schema: &str, name: &str) -> Result<()> {
        validate_schema_object_name(schema, "Schema")?;
        validate_schema_object_name(name, "Sequence")?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::create_sequence(&driver, schema, name).await?;
        Ok(())
    }

    pub async fn save_view_definition(
        &self,
        id: &str,
        schema: &str,
        name: &str,
        ddl: &str,
    ) -> Result<()> {
        validate_schema_object_name(schema, "Schema")?;
        validate_schema_object_name(name, "View")?;
        validate_view_ddl(ddl, schema, name)?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::save_object_definition(&driver, ddl).await?;
        Ok(())
    }

    pub async fn save_sequence_definition(
        &self,
        id: &str,
        schema: &str,
        name: &str,
        ddl: &str,
    ) -> Result<()> {
        validate_schema_object_name(schema, "Schema")?;
        validate_schema_object_name(name, "Sequence")?;
        validate_sequence_ddl(ddl, schema, name)?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::save_object_definition(&driver, ddl).await?;
        Ok(())
    }

    pub async fn index_definition(
        &self,
        id: &str,
        schema: &str,
        table: &str,
        name: &str,
    ) -> Result<String> {
        validate_table_name(schema, table)?;
        validate_schema_object_name(name, "Index")?;
        let (driver, _) = self.connected_driver(id).await?;
        let Some((ddl, constraint_name)) =
            queries::get_index_ddl(&driver, schema, table, name).await?
        else {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.indexWasNotFound",
                "Index was not found",
            )));
        };
        if let Some(constraint_name) = constraint_name {
            return Err(ApplicationError::InvalidInput(
                Validation::new(
                    "validation.indexManagedByConstraint",
                    format!("Index is managed by constraint {constraint_name}"),
                )
                .param("constraint", constraint_name),
            ));
        }
        Ok(ddl)
    }

    pub async fn save_index_definition(
        &self,
        id: &str,
        schema: &str,
        table: &str,
        name: &str,
        ddl: &str,
    ) -> Result<()> {
        validate_table_name(schema, table)?;
        validate_schema_object_name(name, "Index")?;
        validate_index_ddl(ddl, schema, table, name)?;
        let (driver, _) = self.writable_driver(id).await?;
        let Some((_, constraint_name)) =
            queries::get_index_ddl(&driver, schema, table, name).await?
        else {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.indexWasNotFound",
                "Index was not found",
            )));
        };
        if let Some(constraint_name) = constraint_name {
            return Err(ApplicationError::InvalidInput(
                Validation::new(
                    "validation.indexManagedByConstraint",
                    format!("Index is managed by constraint {constraint_name}"),
                )
                .param("constraint", constraint_name),
            ));
        }
        queries::replace_index_definition(&driver, schema, table, name, ddl).await?;
        Ok(())
    }

    pub async fn create_trigger(&self, id: &str, schema: &str, input: TriggerInput) -> Result<()> {
        validate_schema_object_name(schema, "Schema")?;
        validate_schema_object_name(&input.name, "Trigger")?;
        validate_schema_object_name(&input.table, "Table")?;
        if input.function.trim().is_empty() || input.function.chars().any(char::is_control) {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.triggerFunctionIsRequiredAndCannot",
                "Trigger function is required and cannot contain control characters",
            )));
        }
        let (driver, _) = self.writable_driver(id).await?;
        queries::create_trigger(
            &driver,
            schema,
            &input.name,
            &input.table,
            &input.timing,
            &input.events,
            &input.function,
        )
        .await?;
        Ok(())
    }

    pub async fn function_definitions(
        &self,
        id: &str,
        schema: &str,
        name: &str,
    ) -> Result<Vec<FunctionDefinitionView>> {
        validate_schema_object_name(schema, "Schema")?;
        validate_schema_object_name(name, "Function")?;
        let (driver, _) = self.connected_driver(id).await?;
        Ok(queries::get_function_ddl(&driver, schema, name)
            .await?
            .into_iter()
            .map(|definition| FunctionDefinitionView {
                ddl: definition.ddl,
                args: definition.args,
                oid: definition.oid,
            })
            .collect())
    }

    pub async fn validate_function_definition(
        &self,
        id: &str,
        ddl: &str,
    ) -> Result<Option<String>> {
        validate_function_ddl(ddl)?;
        let (driver, _) = self.connected_driver(id).await?;
        Ok(queries::validate_function(&driver, ddl).await?)
    }

    pub async fn save_function_definition(&self, id: &str, ddl: &str) -> Result<()> {
        validate_function_ddl(ddl)?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::save_function(&driver, ddl).await?;
        Ok(())
    }

    pub async fn save_trigger_definition(&self, id: &str, ddl: &str) -> Result<()> {
        validate_trigger_ddl(ddl)?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::save_function(&driver, ddl).await?;
        Ok(())
    }

    /// Runs an existing, already-deployed function or procedure with the given IN/INOUT/
    /// VARIADIC argument values (bound as real query parameters, never interpolated into SQL).
    pub async fn run_routine(
        &self,
        id: &str,
        schema: &str,
        name: &str,
        is_procedure: bool,
        params: Vec<Option<String>>,
    ) -> Result<QueryResult> {
        validate_schema_object_name(schema, "Schema")?;
        validate_schema_object_name(
            name,
            if is_procedure {
                "Procedure"
            } else {
                "Function"
            },
        )?;
        let (driver, _) = self.writable_driver(id).await?;
        let started = Instant::now();
        let result = queries::call_routine(&driver, schema, name, is_procedure, &params).await?;
        Ok(QueryResult {
            columns: result.columns,
            rows: result.rows,
            duration_ms: started.elapsed().as_millis() as u64,
            total_rows: result.total_rows,
            rolled_back: false,
            column_types: Vec::new(),
            notices: Vec::new(),
            cursor: None,
        })
    }

    pub async fn delete_routine(
        &self,
        id: &str,
        schema: &str,
        name: &str,
        identity_arguments: &str,
        is_procedure: bool,
    ) -> Result<()> {
        validate_schema_object_name(schema, "Schema")?;
        validate_schema_object_name(
            name,
            if is_procedure {
                "Procedure"
            } else {
                "Function"
            },
        )?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::drop_routine(&driver, schema, name, identity_arguments, is_procedure).await?;
        Ok(())
    }

    pub async fn delete_trigger(
        &self,
        id: &str,
        schema: &str,
        table: &str,
        name: &str,
    ) -> Result<()> {
        validate_schema_object_name(schema, "Schema")?;
        validate_schema_object_name(table, "Table")?;
        validate_schema_object_name(name, "Trigger")?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::drop_trigger(&driver, schema, table, name).await?;
        Ok(())
    }

    pub async fn erd(&self, id: &str, schema: &str) -> Result<ErdView> {
        let (driver, _) = self.connected_driver(id).await?;
        let data = queries::get_erd_data(&driver, schema).await?;
        Ok(ErdView {
            schema: schema.to_string(),
            data: serde_json::to_value(data).unwrap_or(serde_json::Value::Null),
        })
    }

    pub async fn admin(&self, id: &str) -> Result<AdminView> {
        let (driver, _) = self.connected_driver(id).await?;
        let (activity, locks) =
            tokio::join!(queries::get_activity(&driver), queries::get_locks(&driver),);
        Ok(AdminView {
            activity: serde_json::to_value(activity?).unwrap_or(serde_json::Value::Null),
            locks: serde_json::to_value(locks?).unwrap_or(serde_json::Value::Null),
        })
    }

    /// Replication state for the Administration monitor. Read-only on primary and standby.
    pub async fn replication_status(&self, id: &str) -> Result<ReplicationStatus> {
        let (driver, _) = self.connected_driver(id).await?;
        Ok(queries::get_replication_status(&driver).await?)
    }

    /// Closes another session of the same database. Refused on a read-only connection: it rolls
    /// back somebody's work, which PostgreSQL itself allows in a read-only session.
    pub async fn terminate_session(&self, id: &str, pid: i32, backend_start: &str) -> Result<()> {
        if pid <= 0 {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.activityPidMustBePositive",
                "Activity PID must be positive",
            )));
        }
        let (driver, _) = self.writable_driver(id).await?;
        if queries::terminate_session(&driver, pid, backend_start).await? {
            Ok(())
        } else {
            Err(ApplicationError::InvalidInput(Validation::new(
                "validation.sessionNoLongerExists",
                "The session no longer exists",
            )))
        }
    }

    pub async fn cancel_activity(&self, id: &str, pid: i32) -> Result<()> {
        if pid <= 0 {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.activityPidMustBePositive",
                "Activity PID must be positive",
            )));
        }
        let (driver, _) = self.connected_driver(id).await?;
        queries::cancel_activity(&driver, pid).await?;
        Ok(())
    }

    pub async fn list_cron_jobs(&self, id: &str) -> Result<CronJobsView> {
        let (driver, _) = self.connected_driver(id).await?;
        let jobs = queries::get_jobs(&driver).await?;
        Ok(CronJobsView {
            installed: jobs.installed,
            jobs: jobs
                .jobs
                .into_iter()
                .map(|job| CronJobView {
                    id: job.jobid,
                    name: job.jobname,
                    schedule: job.schedule,
                    command: job.command,
                    database: job.database,
                    username: job.username,
                    active: job.active,
                    last_status: job.last_status,
                    last_run: job.last_run,
                    last_message: job.last_msg,
                })
                .collect(),
        })
    }

    pub async fn set_cron_job_active(&self, id: &str, job_id: i64, active: bool) -> Result<()> {
        validate_job_id(job_id)?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::toggle_job(&driver, job_id, active).await?;
        Ok(())
    }

    pub async fn create_cron_job(&self, id: &str, input: CronJobInput) -> Result<()> {
        let (name, schedule, command) = validate_cron_job_input(input)?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::create_job(&driver, name.as_deref(), &schedule, &command).await?;
        Ok(())
    }

    pub async fn update_cron_job(&self, id: &str, job_id: i64, input: CronJobInput) -> Result<()> {
        validate_job_id(job_id)?;
        let (_, schedule, command) = validate_cron_job_input(input)?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::update_job(&driver, job_id, &schedule, &command).await?;
        Ok(())
    }

    pub async fn cron_job_runs(&self, id: &str, job_id: i64) -> Result<Vec<CronJobRunView>> {
        validate_job_id(job_id)?;
        let (driver, _) = self.connected_driver(id).await?;
        Ok(queries::get_job_runs(&driver, job_id)
            .await?
            .into_iter()
            .map(|run| CronJobRunView {
                id: run.runid,
                status: run.status,
                return_message: run.return_message,
                start_time: run.start_time,
                end_time: run.end_time,
                duration_seconds: run.duration_sec,
            })
            .collect())
    }

    pub async fn delete_cron_job(&self, id: &str, job_id: i64) -> Result<()> {
        validate_job_id(job_id)?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::delete_job(&driver, job_id).await?;
        Ok(())
    }

    pub async fn list_extensions(&self, id: &str) -> Result<ExtensionsView> {
        let (driver, _) = self.connected_driver(id).await?;
        let extensions = queries::get_extensions(&driver).await?;
        let to_view = |extension: queries::ExtensionInfo| ExtensionView {
            name: extension.name,
            default_version: extension.default_version,
            installed_version: extension.installed_version,
            comment: extension.comment,
        };
        Ok(ExtensionsView {
            installed: extensions.installed.into_iter().map(to_view).collect(),
            available: extensions.available.into_iter().map(to_view).collect(),
        })
    }

    pub async fn install_extension(&self, id: &str, name: &str) -> Result<()> {
        let name = validate_extension_name(name)?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::ext_install(&driver, &name).await?;
        Ok(())
    }

    pub async fn drop_extension(&self, id: &str, name: &str) -> Result<()> {
        let name = validate_extension_name(name)?;
        if name.eq_ignore_ascii_case("plpgsql") {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.theBuiltInPlpgsqlExtensionIs",
                "The built-in plpgsql extension is protected",
            )));
        }
        let (driver, _) = self.writable_driver(id).await?;
        queries::ext_drop(&driver, &name).await?;
        Ok(())
    }

    pub async fn query_stats(&self, id: &str) -> Result<QueryStatsView> {
        let (driver, _) = self.connected_driver(id).await?;
        let stats = queries::get_query_stats(&driver).await?;
        Ok(QueryStatsView {
            installed: stats.installed,
            queries: stats
                .queries
                .into_iter()
                .map(|row| QueryStatView {
                    query: row.query,
                    calls: row.calls,
                    total_exec_ms: row.total_exec_ms,
                    mean_exec_ms: row.mean_exec_ms,
                    rows: row.rows,
                })
                .collect(),
        })
    }

    pub async fn reset_query_stats(&self, id: &str) -> Result<()> {
        let (driver, _) = self.writable_driver(id).await?;
        queries::reset_query_stats(&driver).await?;
        Ok(())
    }

    pub async fn run_table_maintenance(
        &self,
        id: &str,
        schema: &str,
        table: &str,
        operation: TableMaintenanceOperation,
    ) -> Result<()> {
        if schema.is_empty() || table.is_empty() || schema.contains('\0') || table.contains('\0') {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.schemaAndTableAreRequiredFor",
                "Schema and table are required for maintenance",
            )));
        }
        let (driver, _) = self.writable_driver(id).await?;
        queries::run_vacuum(&driver, schema, table, operation.sql()).await?;
        Ok(())
    }

    pub async fn list_roles(&self, id: &str) -> Result<Vec<RoleView>> {
        let (driver, _) = self.connected_driver(id).await?;
        Ok(queries::get_roles(&driver)
            .await?
            .into_iter()
            .map(|role| RoleView {
                name: role.rolname,
                superuser: role.rolsuper,
                create_database: role.rolcreatedb,
                create_role: role.rolcreaterole,
                login: role.rolcanlogin,
                connection_limit: role.rolconnlimit,
                valid_until: role.rolvaliduntil,
            })
            .collect())
    }

    pub async fn create_role(&self, id: &str, input: CreateRoleInput) -> Result<()> {
        let name = validate_role_name(&input.name)?;
        if input.connection_limit < -1 {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.roleConnectionLimitMustBe1",
                "Role connection limit must be -1 or greater",
            )));
        }
        let (driver, _) = self.writable_driver(id).await?;
        queries::create_role(
            &driver,
            &queries::NewRole {
                name,
                login: input.login,
                createdb: input.create_database,
                createrole: input.create_role,
                superuser: input.superuser,
                conn_limit: input.connection_limit,
                valid_until: normalize_role_valid_until(input.valid_until.as_deref())?,
                ..Default::default()
            },
        )
        .await?;
        Ok(())
    }

    pub async fn update_role(&self, id: &str, name: &str, input: UpdateRoleInput) -> Result<()> {
        let name = validate_role_name(name)?;
        if input.connection_limit < -1 {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.roleConnectionLimitMustBe1",
                "Role connection limit must be -1 or greater",
            )));
        }
        let valid_until = normalize_role_valid_until(input.valid_until.as_deref())?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::update_role(
            &driver,
            &name,
            input.login,
            input.create_database,
            input.create_role,
            input.superuser,
            input.connection_limit,
            valid_until.as_deref(),
            None,
        )
        .await?;
        Ok(())
    }

    pub async fn delete_role(&self, id: &str, name: &str) -> Result<()> {
        let name = validate_role_name(name)?;
        let (driver, _) = self.writable_driver(id).await?;
        queries::drop_role(&driver, &name).await?;
        Ok(())
    }

    /// Runs `pg_dump` with credentials supplied through Secret Service and returns bounded logs.
    /// The caller chooses the operation id up front so a second IPC call can cancel it while it
    /// is running.
    pub async fn run_backup(
        &self,
        id: &str,
        operation_id: &str,
        options: BackupOptionsInput,
    ) -> Result<ToolResultView> {
        if options.output.trim().is_empty() {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.backupOutputIsRequired",
                "Backup output is required",
            )));
        }
        validate_file_path(&options.output, "Backup output")?;
        if options.compression.is_some_and(|level| level > 9) {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.backupCompressionMustBeBetween0",
                "Backup compression must be between 0 and 9",
            )));
        }
        self.consume_file_authorization(&options.output, FileAuthorizationPurpose::Backup)
            .await?;
        let format = match options.format {
            BackupFormat::Plain => DumpFormat::Plain,
            BackupFormat::Custom => DumpFormat::Custom,
            BackupFormat::Directory => DumpFormat::Directory,
        };
        let core_options = DumpOptions {
            output: options.output.into(),
            format,
            compression: options.compression,
            schemas: options.schemas,
            tables: options.tables,
        };
        self.run_tool_operation(id, operation_id, ToolOperation::Dump(core_options))
            .await
    }

    /// Runs `pg_restore`/`psql` with the connection's stored credentials.
    pub async fn run_restore(
        &self,
        id: &str,
        operation_id: &str,
        options: RestoreOptionsInput,
    ) -> Result<ToolResultView> {
        self.writable_driver(id).await?;
        if options.input.trim().is_empty() || options.target_database.trim().is_empty() {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.restoreInputAndTargetDatabaseAre",
                "Restore input and target database are required",
            )));
        }
        validate_file_path(&options.input, "Restore input")?;
        self.consume_file_authorization(&options.input, FileAuthorizationPurpose::Restore)
            .await?;
        let core_options = RestoreOptions {
            input: options.input.into(),
            target_database: options.target_database,
            clean: options.clean,
            single_transaction: options.single_transaction,
        };
        self.run_tool_operation(id, operation_id, ToolOperation::Restore(core_options))
            .await
    }

    pub async fn cancel_operation(&self, operation_id: &str) -> Result<()> {
        let sender = self.operations.lock().await.get(operation_id).cloned();
        match sender {
            Some(sender) => sender.send(true).map_err(|_| {
                ApplicationError::Operation("Operation has already finished".to_string())
            }),
            None => Err(ApplicationError::Operation(
                "Operation not found".to_string(),
            )),
        }
    }

    pub async fn authorize_file_path(
        &self,
        path: &str,
        purpose: FileAuthorizationPurpose,
    ) -> Result<()> {
        validate_file_path(path, "Selected path")?;
        validate_selected_path(path, purpose)?;
        self.authorized_files
            .lock()
            .await
            .insert(path.to_string(), (purpose, Instant::now()));
        Ok(())
    }

    /// Like `consume_file_authorization`, but leaves the authorization in place for a later call.
    async fn check_file_authorization(
        &self,
        path: &str,
        purpose: FileAuthorizationPurpose,
    ) -> Result<()> {
        const FILE_AUTHORIZATION_TTL: Duration = Duration::from_secs(10 * 60);
        let authorized = self.authorized_files.lock().await.get(path).is_some_and(
            |(authorized_purpose, created)| {
                *authorized_purpose == purpose && created.elapsed() <= FILE_AUTHORIZATION_TTL
            },
        );
        if authorized {
            Ok(())
        } else {
            Err(ApplicationError::InvalidInput(Validation::new(
                "validation.chooseTheFileAgainWithThe",
                "Choose the file again with the native file picker before running this operation",
            )))
        }
    }

    async fn consume_file_authorization(
        &self,
        path: &str,
        purpose: FileAuthorizationPurpose,
    ) -> Result<()> {
        const FILE_AUTHORIZATION_TTL: Duration = Duration::from_secs(10 * 60);
        let authorization = self.authorized_files.lock().await.remove(path);
        if authorization.is_some_and(|(authorized_purpose, created)| {
            authorized_purpose == purpose && created.elapsed() <= FILE_AUTHORIZATION_TTL
        }) {
            Ok(())
        } else {
            Err(ApplicationError::InvalidInput(Validation::new(
                "validation.chooseTheFileAgainWithThe",
                "Choose the file again with the native file picker before running this operation",
            )))
        }
    }

    pub fn assistant_settings(&self) -> assistant::Settings {
        store::get_ai_settings()
    }

    /// Persists the Assistant settings. When the OpenAI-compatible provider is selected, its base
    /// URL is normalized and must pass the same https/loopback rule enforced before each request.
    pub fn save_assistant_settings(
        &self,
        mut settings: assistant::Settings,
    ) -> Result<assistant::Settings> {
        if settings.provider == assistant::Provider::OpenAiCompatible {
            settings.openai_compatible_base_url =
                assistant::normalize_base_url(&settings.openai_compatible_base_url)
                    .map_err(assistant_error)?;
        }
        store::save_ai_settings(&settings)?;
        Ok(settings)
    }

    pub async fn assistant_models(&self, provider: assistant::Provider) -> Result<Vec<String>> {
        assistant::list_models(&store::get_ai_settings(), provider)
            .await
            .map_err(assistant_error)
    }

    pub async fn save_assistant_key(&self, provider: assistant::Provider, key: &str) -> Result<()> {
        assistant::save_key(provider, key)
            .await
            .map_err(assistant_error)
    }

    pub async fn clear_assistant_key(&self, provider: assistant::Provider) -> Result<()> {
        assistant::clear_key(provider)
            .await
            .map_err(assistant_error)
    }

    pub async fn github_status(&self) -> Result<GithubConnection> {
        github::status()
            .await
            .map_err(|error| ApplicationError::Github(error.to_string()))
    }

    pub async fn connect_github(
        &self,
        settings: GithubSettings,
        token: &str,
    ) -> Result<GithubConnection> {
        github::connect(&settings, token)
            .await
            .map_err(|error| ApplicationError::Github(error.to_string()))
    }

    pub async fn connect_github_token(&self, token: &str) -> Result<GithubConnection> {
        github::connect_token(token)
            .await
            .map_err(|error| ApplicationError::Github(error.to_string()))
    }

    pub async fn disconnect_github(&self) -> Result<()> {
        github::clear_token()
            .await
            .map_err(|error| ApplicationError::Github(error.to_string()))
    }

    pub async fn github_branches(&self) -> Result<Vec<GithubBranch>> {
        github::branches()
            .await
            .map_err(|error| ApplicationError::Github(error.to_string()))
    }

    pub async fn github_repositories(&self) -> Result<Vec<GithubRepository>> {
        github::repositories()
            .await
            .map_err(|error| ApplicationError::Github(error.to_string()))
    }

    pub fn select_github_repository(
        &self,
        owner: &str,
        repository: &str,
    ) -> Result<GithubConnection> {
        github::select_repository(owner, repository)
            .map_err(|error| ApplicationError::Github(error.to_string()))
    }

    pub async fn github_file(&self, branch: &str, path: &str) -> Result<Option<String>> {
        github::file(branch, path)
            .await
            .map_err(|error| ApplicationError::Github(error.to_string()))
    }

    pub async fn github_commit_file(
        &self,
        branch: &str,
        path: &str,
        content: &str,
        message: &str,
    ) -> Result<String> {
        github::commit_file(branch, path, content, message)
            .await
            .map_err(|error| ApplicationError::Github(error.to_string()))
    }

    pub async fn github_compare(&self, base: &str, head: &str) -> Result<String> {
        github::compare(base, head)
            .await
            .map_err(|error| ApplicationError::Github(error.to_string()))
    }

    pub async fn github_create_pull_request(
        &self,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
    ) -> Result<GithubPullRequest> {
        github::create_pull_request(title, body, head, base)
            .await
            .map_err(|error| ApplicationError::Github(error.to_string()))
    }

    pub fn assistant_history(&self, id: &str) -> Vec<AssistantMessageView> {
        assistant_history_view(&store::get_ai_history(id))
    }

    pub fn clear_assistant_history(&self, id: &str) -> Result<()> {
        store::clear_ai_history(id)?;
        Ok(())
    }

    pub async fn assistant_send(&self, id: &str, message: &str) -> Result<AssistantReplyView> {
        let message = message.trim();
        if message.is_empty() {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.assistantMessageIsRequired",
                "Assistant message is required",
            )));
        }
        let settings = store::get_ai_settings();
        let mut history = store::get_ai_history(id);
        history.push(assistant::AiMessage {
            role: assistant::AiRole::User,
            content: message.to_string(),
            tool_label: None,
        });
        store::save_ai_history(id, &history)?;

        let max_rounds = settings.max_rounds_per_message.clamp(1, 20);
        let mut final_reply = None;
        let mut input_tokens = 0;
        let mut output_tokens = 0;
        let mut estimated_cost_usd = 0.0;
        let mut has_cost = false;
        for round in 0..max_rounds {
            let reply = if round == 0 {
                assistant::send(&settings, &history).await
            } else {
                assistant::continue_after_tool(&settings, &history).await
            }
            .map_err(assistant_error)?;
            input_tokens += reply.input_tokens;
            output_tokens += reply.output_tokens;
            if let Some(cost) = reply.estimated_cost_usd {
                estimated_cost_usd += cost;
                has_cost = true;
            }
            if !reply.text.is_empty() {
                final_reply = Some(reply.text.clone());
                history.push(assistant::AiMessage {
                    role: assistant::AiRole::Assistant,
                    content: reply.text,
                    tool_label: None,
                });
            }
            let has_tools = !reply.tool_calls.is_empty();
            for call in reply.tool_calls {
                let (driver, _) = self.connected_driver(id).await?;
                let outcome = assistant::run_tool(&driver, &call)
                    .await
                    .map_err(|error| error.to_string());
                history.push(assistant::tool_result_message(&call.name, outcome));
            }
            store::save_ai_history(id, &history)?;
            if !has_tools {
                break;
            }
        }
        Ok(AssistantReplyView {
            text: final_reply.unwrap_or_default(),
            input_tokens,
            output_tokens,
            estimated_cost_usd: has_cost.then_some(estimated_cost_usd),
            history: assistant_history_view(&history),
        })
    }

    async fn run_tool_operation(
        &self,
        id: &str,
        operation_id: &str,
        operation: ToolOperation,
    ) -> Result<ToolResultView> {
        if operation_id.trim().is_empty() {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.operationIdIsRequired",
                "Operation id is required",
            )));
        }
        let (driver, conn) = self.connected_context(id).await?;
        let password = secrets::get_password(split_session_id(id).0).await?;
        let cancel_rx = self.register_operation(operation_id).await?;
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let operation_id_owned = operation_id.to_string();
        let task = tokio::spawn(async move {
            let connection = ToolConnection {
                password: &password,
                database: &conn.database,
                user: &conn.user,
            };
            match operation {
                ToolOperation::Dump(options) => {
                    backup::run_dump(&driver, connection, options, cancel_rx, events_tx).await
                }
                ToolOperation::Restore(options) => {
                    backup::run_restore(&driver, connection, options, cancel_rx, events_tx).await
                }
            }
        });
        while let Some(event) = events_rx.recv().await {
            if matches!(event, ToolEvent::Finished(_)) {
                break;
            }
        }
        let result = match task.await {
            Ok(Ok(result)) => result,
            Ok(Err(CoreError::Io(error))) if error.kind() == std::io::ErrorKind::NotFound => {
                self.finish_operation(operation_id).await;
                return Err(ApplicationError::InvalidInput(Validation::new(
                    "validation.requiredPostgresqlClientToolIsNot",
                    "Required PostgreSQL client tool is not installed",
                )));
            }
            Ok(Err(error)) => {
                self.finish_operation(operation_id).await;
                return Err(error.into());
            }
            Err(error) => {
                self.finish_operation(operation_id).await;
                return Err(ApplicationError::Operation(error.to_string()));
            }
        };
        self.finish_operation(operation_id).await;
        Ok(ToolResultView {
            operation_id: operation_id_owned,
            exit_code: result.exit_code,
            cancelled: result.cancelled,
            succeeded: result.succeeded(),
            logs: vec![if result.cancelled {
                "Operation cancelled".to_string()
            } else if result.succeeded() {
                "PostgreSQL tool completed successfully".to_string()
            } else {
                format!(
                    "PostgreSQL tool failed with exit code {}",
                    result
                        .exit_code
                        .map_or_else(|| "unknown".to_string(), |code| code.to_string())
                )
            }],
        })
    }

    async fn execute(
        &self,
        id: &str,
        sql: &str,
        mode: ExecutionMode,
        operation_id: Option<&str>,
    ) -> Result<QueryResult> {
        if sql.trim().is_empty() {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.sqlMustNotBeEmpty",
                "SQL must not be empty",
            )));
        }
        let (driver, conn_label) = self.connected_driver(id).await?;
        if driver.is_read_only() && reenables_writes(sql) {
            return Err(ApplicationError::ReadOnly(id.to_string()));
        }
        let cancel_rx = match operation_id {
            Some(operation_id) => Some(self.register_operation(operation_id).await?),
            None => None,
        };
        let started = Instant::now();
        let mut open_cursor = None;
        let core_result = match (mode, cancel_rx) {
            (ExecutionMode::Paged, Some(cancel_rx)) => {
                match queries::open_result(&driver, sql, RESULT_PAGE_ROWS, cancel_rx.clone()).await
                {
                    Ok(Some((first, cursor))) => {
                        open_cursor = cursor;
                        Ok(first)
                    }
                    Ok(None) => queries::execute_query_cancelable(&driver, sql, cancel_rx).await,
                    Err(error) => Err(error),
                }
            }
            (ExecutionMode::Script, Some(cancel_rx)) => {
                queries::execute_script_cancelable(&driver, sql, cancel_rx).await
            }
            (ExecutionMode::Script, None) => queries::execute_script(&driver, sql).await,
            (_, Some(cancel_rx)) => {
                queries::execute_query_cancelable(&driver, sql, cancel_rx).await
            }
            (_, None) => queries::execute_query(&driver, sql).await,
        };
        if let Some(operation_id) = operation_id {
            self.finish_operation(operation_id).await;
        }
        let result = core_result?;
        let duration_ms = started.elapsed().as_millis() as i64;
        let _ = store::add_history(store::HistoryEntry {
            id: String::new(),
            sql: sql.to_string(),
            conn_id: id.to_string(),
            conn_label,
            timestamp: now_millis(),
            duration_ms,
            row_count: result.total_rows as i64,
        });
        let cursor = match (open_cursor, operation_id) {
            (Some(cursor), Some(token)) => {
                self.keep_result_open(token, id, cursor).await;
                Some(token.to_string())
            }
            _ => None,
        };
        Ok(QueryResult {
            columns: result.columns,
            rows: result.rows,
            duration_ms: duration_ms as u64,
            total_rows: result.total_rows,
            rolled_back: result.rolled_back,
            column_types: result.column_types,
            notices: result.notices,
            cursor,
        })
    }

    async fn explain(
        &self,
        id: &str,
        sql: &str,
        operation_id: Option<&str>,
    ) -> Result<QueryResult> {
        if sql.trim().is_empty() {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.sqlMustNotBeEmpty",
                "SQL must not be empty",
            )));
        }
        let (driver, conn_label) = self.connected_driver(id).await?;
        let cancel_rx = match operation_id {
            Some(operation_id) => Some(self.register_operation(operation_id).await?),
            None => None,
        };
        let started = Instant::now();
        let core_result = match cancel_rx {
            Some(cancel_rx) => queries::execute_explain_cancelable(&driver, sql, cancel_rx).await,
            None => queries::execute_explain(&driver, sql).await,
        };
        if let Some(operation_id) = operation_id {
            self.finish_operation(operation_id).await;
        }
        let plan = core_result?;
        let duration_ms = started.elapsed().as_millis() as i64;
        let _ = store::add_history(store::HistoryEntry {
            id: String::new(),
            sql: sql.to_string(),
            conn_id: id.to_string(),
            conn_label,
            timestamp: now_millis(),
            duration_ms,
            row_count: 1,
        });
        let mut row = serde_json::Map::new();
        row.insert("QUERY PLAN".to_string(), plan);
        Ok(QueryResult {
            columns: vec!["QUERY PLAN".to_string()],
            rows: vec![row],
            duration_ms: duration_ms as u64,
            total_rows: 1,
            rolled_back: false,
            column_types: Vec::new(),
            notices: Vec::new(),
            cursor: None,
        })
    }

    async fn register_operation(&self, operation_id: &str) -> Result<watch::Receiver<bool>> {
        if operation_id.trim().is_empty() {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.operationIdIsRequired",
                "Operation id is required",
            )));
        }
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mut operations = self.operations.lock().await;
        if operations.contains_key(operation_id) {
            return Err(ApplicationError::Operation(
                "Operation id is already in use".to_string(),
            ));
        }
        operations.insert(operation_id.to_string(), cancel_tx);
        Ok(cancel_rx)
    }

    async fn finish_operation(&self, operation_id: &str) {
        self.operations.lock().await.remove(operation_id);
    }

    async fn connected_driver(&self, id: &str) -> Result<(PostgresDriver, String)> {
        let manager = self.manager.lock().await;
        let managed = manager
            .get(id)
            .ok_or_else(|| ApplicationError::ConnectionNotFound(id.to_string()))?;
        if managed.status != ConnectionStatus::Connected {
            return Err(ApplicationError::ConnectionNotActive(id.to_string()));
        }
        let driver = manager
            .get_driver_handle(id)
            .ok_or_else(|| ApplicationError::ConnectionNotActive(id.to_string()))?;
        Ok((driver, managed.conn.label.clone()))
    }

    /// `connected_driver` for Draco's own write operations: a read-only connection refuses them
    /// before anything reaches the server.
    async fn writable_driver(&self, id: &str) -> Result<(PostgresDriver, String)> {
        let (driver, label) = self.connected_driver(id).await?;
        if driver.is_read_only() {
            return Err(ApplicationError::ReadOnly(id.to_string()));
        }
        Ok((driver, label))
    }

    async fn connected_context(&self, id: &str) -> Result<(PostgresDriver, DbConnection)> {
        let manager = self.manager.lock().await;
        let managed = manager
            .get(id)
            .ok_or_else(|| ApplicationError::ConnectionNotFound(id.to_string()))?;
        if managed.status != ConnectionStatus::Connected {
            return Err(ApplicationError::ConnectionNotActive(id.to_string()));
        }
        let driver = manager
            .get_driver_handle(id)
            .ok_or_else(|| ApplicationError::ConnectionNotActive(id.to_string()))?;
        Ok((driver, managed.conn.clone()))
    }

    fn view_for(&self, manager: &ConnectionManager, conn: DbConnection) -> ConnectionView {
        let managed = manager.get(&conn.id);
        let parent_id = match split_session_id(&conn.id) {
            (parent, Some(_)) => Some(parent.to_string()),
            _ => None,
        };
        ConnectionView {
            id: conn.id,
            parent_id,
            label: conn.label,
            host: conn.host,
            port: conn.port,
            database: conn.database,
            user: conn.user,
            ssl: conn.ssl,
            ssl_verify: conn.ssl_verify,
            ssl_ca_path: conn.ssl_ca_path,
            ssh_enabled: conn.ssh_enabled,
            ssh_host: conn.ssh_host,
            ssh_port: conn.ssh_port,
            ssh_user: conn.ssh_user,
            ssh_key_path: conn.ssh_key_path,
            ssh_jump_host: conn.ssh_jump_host,
            ssh_jump_port: conn.ssh_jump_port,
            ssh_jump_user: conn.ssh_jump_user,
            ssh_jump_key_path: conn.ssh_jump_key_path,
            favorite: conn.favorite,
            folder_id: conn.folder_id,
            environment: conn.environment,
            read_only: conn.read_only,
            state: managed
                .map(|m| m.status.into())
                .unwrap_or(ConnectionState::Disconnected),
            error: managed.and_then(|m| m.error.as_ref().map(|_| "Connection failed".to_string())),
        }
    }
}

enum ToolOperation {
    Dump(DumpOptions),
    Restore(RestoreOptions),
}

/// File operations are intentionally limited to an explicit absolute path supplied by the user
/// (normally from a future native file picker). Relative paths and parent traversal are rejected;
/// no generic filesystem command is exposed to the webview.
fn validate_file_path(value: &str, label: &str) -> Result<()> {
    let path = Path::new(value.trim());
    if !path.is_absolute()
        || value.contains('\0')
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return Err(ApplicationError::InvalidInput(
            Validation::new(
                "validation.absolutePathRequired",
                format!("{label} must be an absolute path without parent traversal"),
            )
            .label(label),
        ));
    }
    Ok(())
}

fn validate_selected_path(value: &str, purpose: FileAuthorizationPurpose) -> Result<()> {
    let path = Path::new(value);
    match purpose {
        FileAuthorizationPurpose::Backup => {
            let parent = path.parent().ok_or_else(|| {
                ApplicationError::InvalidInput(Validation::new(
                    "validation.backupDestinationHasNoParent",
                    "Backup destination has no parent",
                ))
            })?;
            if !parent.is_dir() {
                return Err(ApplicationError::InvalidInput(Validation::new(
                    "validation.backupDestinationDirectoryDoesNotExist",
                    "Backup destination directory does not exist",
                )));
            }
            if std::fs::symlink_metadata(path)
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
            {
                return Err(ApplicationError::InvalidInput(Validation::new(
                    "validation.backupDestinationCannotBeASymbolic",
                    "Backup destination cannot be a symbolic link",
                )));
            }
        }
        FileAuthorizationPurpose::Import => {
            let metadata = std::fs::symlink_metadata(path).map_err(|_| {
                ApplicationError::InvalidInput(Validation::new(
                    "validation.importFileMustBeARegular",
                    "The import file must be an existing regular file, not a symbolic link",
                ))
            })?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(ApplicationError::InvalidInput(Validation::new(
                    "validation.importFileMustBeARegular",
                    "The import file must be an existing regular file, not a symbolic link",
                )));
            }
        }
        FileAuthorizationPurpose::Restore => {
            let metadata = std::fs::symlink_metadata(path).map_err(|_| {
                ApplicationError::InvalidInput(Validation::new(
                    "validation.restoreInputMustBeAnExisting",
                    "Restore input must be an existing regular file",
                ))
            })?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(ApplicationError::InvalidInput(Validation::new(
                    "validation.restoreInputMustBeARegular",
                    "Restore input must be a regular file, not a symbolic link",
                )));
            }
        }
    }
    Ok(())
}

fn validate_role_name(value: &str) -> Result<String> {
    let name = value.trim();
    if name.is_empty() {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.roleNameIsRequired",
            "Role name is required",
        )));
    }
    if name.len() > 63 {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.roleNameMustBeAtMost",
            "Role name must be at most 63 bytes",
        )));
    }
    if name.contains('\0') || name.chars().any(char::is_control) {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.roleNameContainsInvalidCharacters",
            "Role name contains invalid characters",
        )));
    }
    if name.to_ascii_lowercase().starts_with("pg_") {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.rolesBeginningWithPgAreReserved",
            "Roles beginning with pg_ are reserved by PostgreSQL",
        )));
    }
    Ok(name.to_string())
}

fn normalize_role_valid_until(value: Option<&str>) -> Result<Option<String>> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let bytes = value.as_bytes();
    let valid_shape = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit());
    let valid_date = valid_shape
        && value[0..4].parse::<u16>().is_ok_and(|year| year > 0)
        && value[5..7]
            .parse::<u8>()
            .is_ok_and(|month| (1..=12).contains(&month))
        && value[8..10]
            .parse::<u8>()
            .is_ok_and(|day| (1..=31).contains(&day));
    if !valid_date {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.roleExpirationMustUseYyyyMm",
            "Role expiration must use YYYY-MM-DD",
        )));
    }
    Ok(Some(value.to_string()))
}

fn validate_snippet_name(value: &str) -> Result<String> {
    let name = value.trim();
    if name.is_empty() {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.snippetNameIsRequired",
            "Snippet name is required",
        )));
    }
    if name.chars().count() > 120 {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.snippetNameMustBeAtMost",
            "Snippet name must be at most 120 characters",
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.snippetNameContainsInvalidCharacters",
            "Snippet name contains invalid characters",
        )));
    }
    Ok(name.to_string())
}

fn validate_job_id(job_id: i64) -> Result<()> {
    if job_id <= 0 {
        Err(ApplicationError::InvalidInput(Validation::new(
            "validation.scheduledJobIdMustBePositive",
            "Scheduled job id must be positive",
        )))
    } else {
        Ok(())
    }
}

fn validate_schema_object_name(value: &str, label: &str) -> Result<()> {
    if value.trim().is_empty() || value.contains('\0') || value.chars().any(char::is_control) {
        return Err(ApplicationError::InvalidInput(
            Validation::new(
                "validation.objectNameRequired",
                format!("{label} name is required and cannot contain control characters"),
            )
            .label(label),
        ));
    }
    if value.len() > 63 {
        return Err(ApplicationError::InvalidInput(
            Validation::new(
                "validation.objectNameTooLong",
                format!("{label} name must be at most 63 bytes"),
            )
            .label(label),
        ));
    }
    Ok(())
}

fn new_table_column(input: CreateTableColumnInput) -> Result<queries::NewTableColumn> {
    queries::validate_table_column_definition(
        &input.name,
        &input.data_type,
        input.default.as_deref(),
    )?;
    let references = input
        .references
        .map(|reference| -> Result<queries::NewColumnReference> {
            validate_schema_object_name(&reference.schema, "Referenced schema")?;
            validate_schema_object_name(&reference.table, "Referenced table")?;
            validate_schema_object_name(&reference.column, "Referenced column")?;
            Ok(queries::NewColumnReference {
                schema: reference.schema,
                table: reference.table,
                column: reference.column,
                on_delete: reference.on_delete,
            })
        })
        .transpose()?;
    Ok(queries::NewTableColumn {
        name: input.name,
        data_type: input.data_type,
        nullable: input.nullable,
        primary_key: input.primary_key,
        unique: input.unique,
        default: input.default,
        references,
    })
}

fn build_alter_table_preview(
    schema: &str,
    table: &str,
    input: AlterTableInput,
    detail: &queries::TableDetail,
) -> Result<AlterTablePreviewView> {
    validate_schema_object_name(&input.new_table_name, "Table")?;
    if input.columns.is_empty() || input.columns.len() > 512 {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.anEditedTableRequiresBetween1",
            "An edited table requires between 1 and 512 column entries",
        )));
    }
    let original_names = detail
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect::<HashSet<_>>();
    let mut supplied_originals = HashSet::new();
    let mut resulting_names = HashSet::new();
    let mut edits = Vec::with_capacity(input.columns.len());
    for column in input.columns {
        if let Some(original_name) = &column.original_name {
            if !original_names.contains(original_name)
                || !supplied_originals.insert(original_name.clone())
            {
                return Err(ApplicationError::InvalidInput(Validation::new(
                    "validation.editedColumnsDoNotMatchThe",
                    "Edited columns do not match the current table",
                )));
            }
        }
        if !column.removed {
            queries::validate_table_column_definition(
                &column.name,
                &column.data_type,
                column.default.as_deref(),
            )?;
            if !resulting_names.insert(column.name.clone()) {
                return Err(ApplicationError::InvalidInput(Validation::new(
                    "validation.theEditedTableContainsDuplicateColumn",
                    "The edited table contains duplicate column names",
                )));
            }
        }
        edits.push(queries::ColumnEdit {
            original_name: column.original_name,
            name: column.name,
            data_type: column.data_type,
            nullable: column.nullable,
            default: column.default,
            primary_key: column.primary_key,
            removed: column.removed,
        });
    }
    if supplied_originals != original_names {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.everyCurrentTableColumnMustBe",
            "Every current table column must be included in an alter request",
        )));
    }
    let primary_key_constraint = detail
        .constraints
        .iter()
        .find(|constraint| constraint.kind == "PRIMARY KEY")
        .map(|constraint| constraint.name.as_str());
    let statements = queries::build_alter_table_statements(
        schema,
        table,
        &input.new_table_name,
        &detail.columns,
        &edits,
        primary_key_constraint,
    );
    let destructive = queries::alter_table_is_destructive(&statements);
    let sql = if statements.is_empty() {
        "-- No changes".to_string()
    } else {
        format!("{};", statements.join(";\n"))
    };
    Ok(AlterTablePreviewView {
        statements,
        sql,
        destructive,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct SqlObjectName {
    schema: Option<String>,
    name: String,
}

struct DdlCursor<'a> {
    input: &'a str,
    offset: usize,
}

impl<'a> DdlCursor<'a> {
    fn new(input: &'a str) -> Self {
        Self { input, offset: 0 }
    }

    fn skip_whitespace(&mut self) {
        while let Some(ch) = self.input[self.offset..].chars().next() {
            if !ch.is_whitespace() {
                break;
            }
            self.offset += ch.len_utf8();
        }
    }

    fn keyword(&mut self, expected: &str) -> bool {
        self.skip_whitespace();
        let remaining = &self.input[self.offset..];
        let Some(candidate) = remaining.get(..expected.len()) else {
            return false;
        };
        if !candidate.eq_ignore_ascii_case(expected) {
            return false;
        }
        if remaining[expected.len()..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$'))
        {
            return false;
        }
        self.offset += expected.len();
        true
    }

    fn identifier(&mut self) -> Option<String> {
        self.skip_whitespace();
        let remaining = &self.input[self.offset..];
        if remaining.starts_with('"') {
            self.offset += 1;
            let mut identifier = String::new();
            loop {
                let rest = &self.input[self.offset..];
                let ch = rest.chars().next()?;
                self.offset += ch.len_utf8();
                if ch == '"' {
                    if self.input[self.offset..].starts_with('"') {
                        identifier.push('"');
                        self.offset += 1;
                    } else {
                        return Some(identifier);
                    }
                } else {
                    identifier.push(ch);
                }
            }
        }

        let mut end = 0;
        for (index, ch) in remaining.char_indices() {
            if ch.is_alphanumeric() || matches!(ch, '_' | '$') {
                end = index + ch.len_utf8();
            } else {
                break;
            }
        }
        if end == 0 {
            return None;
        }
        self.offset += end;
        Some(remaining[..end].to_ascii_lowercase())
    }

    fn qualified_name(&mut self) -> Option<SqlObjectName> {
        let first = self.identifier()?;
        self.skip_whitespace();
        if self.input[self.offset..].starts_with('.') {
            self.offset += 1;
            Some(SqlObjectName {
                schema: Some(first),
                name: self.identifier()?,
            })
        } else {
            Some(SqlObjectName {
                schema: None,
                name: first,
            })
        }
    }
}

fn validate_definition_text<'a>(ddl: &'a str, label: &str) -> Result<&'a str> {
    let ddl = ddl.trim();
    if ddl.is_empty() || ddl.len() > 2_097_152 || ddl.contains('\0') {
        return Err(ApplicationError::InvalidInput(
            Validation::new(
                "validation.definitionRequired",
                format!("{label} definition is required and must be at most 2 MiB"),
            )
            .label(label),
        ));
    }
    Ok(ddl)
}

fn require_target(
    target: Option<SqlObjectName>,
    schema: &str,
    name: &str,
    label: &str,
    require_schema: bool,
) -> Result<()> {
    let matches = target.is_some_and(|target| {
        target.name == name
            && target
                .schema
                .as_deref()
                .is_none_or(|target_schema| target_schema == schema)
            && (!require_schema || target.schema.is_some())
    });
    if matches {
        Ok(())
    } else {
        Err(ApplicationError::InvalidInput(
            Validation::new(
                "validation.definitionTarget",
                format!("The definition must target the selected object ({label})"),
            )
            .label(label),
        ))
    }
}

fn validate_view_ddl(ddl: &str, schema: &str, name: &str) -> Result<()> {
    let ddl = validate_definition_text(ddl, "View")?;
    let mut cursor = DdlCursor::new(ddl);
    if !(cursor.keyword("CREATE")
        && cursor.keyword("OR")
        && cursor.keyword("REPLACE")
        && cursor.keyword("VIEW"))
    {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.onlyCreateOrReplaceViewDefinitions",
            "Only CREATE OR REPLACE VIEW definitions are accepted",
        )));
    }
    require_target(cursor.qualified_name(), schema, name, "view", true)
}

fn validate_sequence_ddl(ddl: &str, schema: &str, name: &str) -> Result<()> {
    let ddl = validate_definition_text(ddl, "Sequence")?;
    let mut cursor = DdlCursor::new(ddl);
    if !(cursor.keyword("ALTER") && cursor.keyword("SEQUENCE")) {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.onlyAlterSequenceDefinitionsAreAccepted",
            "Only ALTER SEQUENCE definitions are accepted",
        )));
    }
    require_target(cursor.qualified_name(), schema, name, "sequence", true)
}

fn validate_index_ddl(ddl: &str, schema: &str, table: &str, name: &str) -> Result<()> {
    let ddl = validate_definition_text(ddl, "Index")?;
    let mut cursor = DdlCursor::new(ddl);
    if !cursor.keyword("CREATE") {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.onlyCreateIndexDefinitionsAreAccepted",
            "Only CREATE INDEX definitions are accepted",
        )));
    }
    cursor.keyword("UNIQUE");
    if !cursor.keyword("INDEX") || cursor.keyword("CONCURRENTLY") {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.onlyTransactionalCreateUniqueIndexDefinitions",
            "Only transactional CREATE [UNIQUE] INDEX definitions are accepted",
        )));
    }
    let index_target = cursor.qualified_name();
    if !cursor.keyword("ON") {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.theIndexDefinitionMustIdentifyIts",
            "The index definition must identify its table",
        )));
    }
    cursor.keyword("ONLY");
    let table_target = cursor.qualified_name();
    require_target(index_target, schema, name, "index", false)?;
    require_target(table_target, schema, table, "index table", true)
}

fn validate_function_ddl(ddl: &str) -> Result<()> {
    let ddl = ddl.trim();
    if ddl.is_empty() || ddl.len() > 2_097_152 || ddl.contains('\0') {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.functionDefinitionIsRequiredAndMust",
            "Function definition is required and must be at most 2 MiB",
        )));
    }
    let prefix = ddl
        .split_whitespace()
        .take(4)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if !(prefix.starts_with("create function ")
        || prefix.starts_with("create procedure ")
        || prefix.starts_with("create or replace function")
        || prefix.starts_with("create or replace procedure"))
    {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.onlyCreateOrReplaceFunctionProcedure",
            "Only CREATE [OR REPLACE] FUNCTION/PROCEDURE definitions are accepted",
        )));
    }
    Ok(())
}

fn validate_trigger_ddl(ddl: &str) -> Result<()> {
    let ddl = ddl.trim();
    if ddl.is_empty() || ddl.len() > 1_048_576 || ddl.contains('\0') {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.triggerDefinitionIsRequiredAndMust",
            "Trigger definition is required and must be at most 1 MiB",
        )));
    }
    let prefix = ddl
        .split_whitespace()
        .take(4)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if !(prefix.starts_with("create trigger ") || prefix.starts_with("create or replace trigger")) {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.onlyCreateOrReplaceTriggerDefinitions",
            "Only CREATE [OR REPLACE] TRIGGER definitions are accepted",
        )));
    }
    Ok(())
}

struct TableEditMetadata {
    columns: HashSet<String>,
    primary_keys: Vec<String>,
}

async fn table_edit_metadata(
    driver: &PostgresDriver,
    schema: &str,
    table: &str,
) -> Result<TableEditMetadata> {
    let detail = queries::get_table_detail(driver, schema, table).await?;
    let columns = detail
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect::<HashSet<_>>();
    if columns.is_empty() {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.tableWasNotFoundOrHas",
            "Table was not found or has no visible columns",
        )));
    }
    let primary_keys = detail
        .columns
        .into_iter()
        .filter(|column| column.is_primary_key)
        .map(|column| column.name)
        .collect();
    Ok(TableEditMetadata {
        columns,
        primary_keys,
    })
}

/// Tells the user when a sort or filter does not suit the column, instead of a generic failure.
/// Neither the value nor PostgreSQL's message, which repeats it, is included.
fn browse_error(error: CoreError) -> ApplicationError {
    let code = match &error {
        CoreError::Postgres(error) => error.code().map(|code| code.code().to_owned()),
        _ => None,
    };
    match code.as_deref() {
        // undefined_function: `json` has no `=`, `point` cannot be ordered.
        Some("42883") => ApplicationError::InvalidInput(Validation::new(
            "validation.columnTypeDoesNotSupportThis",
            "This column's type does not support this filter or sort",
        )),
        // data_exception: the text is not a valid integer, date, boolean and so on.
        Some(code) if code.starts_with("22") => ApplicationError::InvalidInput(Validation::new(
            "validation.filterValueDoesNotMatch",
            "The filter value does not match the column's type",
        )),
        _ => error.into(),
    }
}

fn validate_table_name(schema: &str, table: &str) -> Result<()> {
    validate_schema_object_name(schema, "Schema")?;
    validate_schema_object_name(table, "Table")
}

fn validate_table_column(column: &str, columns: &HashSet<String>) -> Result<()> {
    validate_schema_object_name(column, "Column")?;
    if !columns.contains(column) {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.columnDoesNotBelongToThe",
            "Column does not belong to the selected table",
        )));
    }
    Ok(())
}

fn validate_table_values(
    values: Vec<TableCellInput>,
    columns: &HashSet<String>,
) -> Result<Vec<(String, serde_json::Value)>> {
    if values.len() > columns.len() {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.tableRowContainsTooManyColumns",
            "Table row contains too many columns",
        )));
    }
    let mut seen = HashSet::with_capacity(values.len());
    values
        .into_iter()
        .map(|cell| {
            validate_table_column(&cell.column, columns)?;
            if !seen.insert(cell.column.clone()) {
                return Err(ApplicationError::InvalidInput(Validation::new(
                    "validation.tableRowContainsADuplicateColumn",
                    "Table row contains a duplicate column",
                )));
            }
            let value = parse_json_value(&cell.value_json)?;
            Ok((cell.column, value))
        })
        .collect()
}

fn parse_table_row(
    values_json: &str,
    columns: &HashSet<String>,
) -> Result<Vec<(String, serde_json::Value)>> {
    if values_json.len() > 8_388_608 {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.tableRowsMustBeAtMost",
            "Table rows must be at most 8 MiB",
        )));
    }
    let values = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(values_json)
        .map_err(|_| {
            ApplicationError::InvalidInput(Validation::new(
                "validation.aNewTableRowMustBe",
                "A new table row must be a valid JSON object",
            ))
        })?
        .into_iter()
        .map(|(column, value)| TableCellInput {
            column,
            value_json: value.to_string(),
        })
        .collect();
    validate_table_values(values, columns)
}

fn validate_row_keys(
    keys: Vec<TableCellInput>,
    primary_keys: &[String],
) -> Result<Vec<(String, serde_json::Value)>> {
    if primary_keys.is_empty() {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.editingRequiresAPrimaryKeyOn",
            "Editing requires a primary key on the table",
        )));
    }
    let mut supplied = HashMap::with_capacity(keys.len());
    for key in keys {
        validate_schema_object_name(&key.column, "Primary key column")?;
        let value = parse_json_value(&key.value_json)?;
        if value.is_null() {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.primaryKeyValuesCannotBeNull",
                "Primary key values cannot be null",
            )));
        }
        if supplied.insert(key.column, value).is_some() {
            return Err(ApplicationError::InvalidInput(Validation::new(
                "validation.primaryKeyContainsADuplicateColumn",
                "Primary key contains a duplicate column",
            )));
        }
    }
    if supplied.len() != primary_keys.len()
        || primary_keys
            .iter()
            .any(|column| !supplied.contains_key(column))
    {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.aCompletePrimaryKeyIsRequired",
            "A complete primary key is required to identify the table row",
        )));
    }
    Ok(primary_keys
        .iter()
        .map(|column| {
            (
                column.clone(),
                supplied
                    .remove(column)
                    .expect("primary key presence was checked"),
            )
        })
        .collect())
}

fn parse_json_value(value: &str) -> Result<serde_json::Value> {
    if value.len() > 1_048_576 {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.tableValuesMustBeAtMost",
            "Table values must be at most 1 MiB each",
        )));
    }
    serde_json::from_str(value).map_err(|_| {
        ApplicationError::InvalidInput(Validation::new(
            "validation.tableValuesMustUseValidJson",
            "Table values must use valid JSON; strings require double quotes",
        ))
    })
}

fn validate_cron_job_input(input: CronJobInput) -> Result<(Option<String>, String, String)> {
    let name = input
        .name
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    if name
        .as_ref()
        .is_some_and(|name| name.chars().count() > 63 || name.chars().any(char::is_control))
    {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.scheduledJobNameMustBeAt",
            "Scheduled job name must be at most 63 characters without control characters",
        )));
    }
    let schedule = input.schedule.trim().to_string();
    if schedule.is_empty()
        || schedule.chars().count() > 100
        || schedule.chars().any(char::is_control)
    {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.scheduledJobScheduleMustBe1",
            "Scheduled job schedule must be 1 to 100 printable characters",
        )));
    }
    let command = input.command.trim().to_string();
    if command.is_empty() || command.len() > 100_000 || command.contains('\0') {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.scheduledJobCommandMustBe1",
            "Scheduled job command must be 1 to 100000 bytes",
        )));
    }
    Ok((name, schedule, command))
}

fn validate_extension_name(value: &str) -> Result<String> {
    let name = value.trim();
    if name.is_empty() {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.extensionNameIsRequired",
            "Extension name is required",
        )));
    }
    if name.len() > 63 || name.chars().any(char::is_control) {
        return Err(ApplicationError::InvalidInput(Validation::new(
            "validation.extensionNameContainsInvalidCharacters",
            "Extension name contains invalid characters",
        )));
    }
    Ok(name.to_string())
}

impl Default for Application {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether `sql` tries to turn a read-only session back into a read-write one. PostgreSQL is what
/// refuses writes on a read-only connection; this check only keeps the editor from undoing that
/// setting, so it errs on the side of refusing (a match inside a string literal also counts).
fn reenables_writes(sql: &str) -> bool {
    let mut text = String::with_capacity(sql.len());
    let mut rest = sql;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("--") {
            rest = after.find('\n').map_or("", |end| &after[end..]);
        } else if let Some(after) = rest.strip_prefix("/*") {
            rest = after.find("*/").map_or("", |end| &after[end + 2..]);
            text.push(' ');
        } else {
            let character = rest.chars().next().unwrap_or_default();
            text.push(character);
            rest = &rest[character.len_utf8()..];
        }
    }
    let words: Vec<String> = text
        .split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    let read_write = words
        .windows(2)
        .any(|pair| pair[0] == "read" && pair[1] == "write");
    let changes_setting = words
        .iter()
        .any(|word| word.ends_with("transaction_read_only"))
        && words
            .iter()
            .any(|word| matches!(word.as_str(), "set" | "set_config" | "reset"));
    read_write || changes_setting
}

impl ConnectionInput {
    fn into_core(self) -> DbConnection {
        DbConnection {
            id: self.id.unwrap_or_default(),
            label: self.label,
            host: self.host,
            port: self.port as u16,
            database: self.database,
            user: self.user,
            ssl: self.ssl,
            ssl_verify: self.ssl_verify,
            ssl_ca_path: self.ssl_ca_path,
            ssh_enabled: self.ssh_enabled,
            ssh_host: self.ssh_host,
            ssh_port: self.ssh_port,
            ssh_user: self.ssh_user,
            ssh_key_path: self.ssh_key_path,
            ssh_jump_host: self.ssh_jump_host,
            ssh_jump_port: self.ssh_jump_port,
            ssh_jump_user: self.ssh_jump_user,
            ssh_jump_key_path: self.ssh_jump_key_path,
            favorite: self.favorite,
            folder_id: self.folder_id,
            environment: self.environment,
            read_only: self.read_only,
        }
    }
}

fn folder_error(error: FolderError) -> ApplicationError {
    ApplicationError::InvalidInput(match error {
        FolderError::NameRequired => {
            Validation::new("validation.folderNameRequired", "Enter a folder name")
        }
        FolderError::NameTooLong => Validation::new(
            "validation.folderNameTooLong",
            format!("The folder name can have at most {MAX_FOLDER_NAME} characters"),
        )
        .param("max", MAX_FOLDER_NAME.to_string()),
        FolderError::DuplicateName => Validation::new(
            "validation.folderNameTaken",
            "There is already a folder with this name here",
        ),
        FolderError::InsideItself => Validation::new(
            "validation.folderInsideItself",
            "A folder cannot be moved into itself or its subfolders",
        ),
        FolderError::NotFound | FolderError::ConnectionNotFound => {
            Validation::new("validation.folderNotFound", "The folder no longer exists")
        }
    })
}

fn validate_input(input: &ConnectionInput) -> Result<()> {
    // A database session is derived from a saved connection and is never saved itself.
    if let Some(id) = &input.id {
        if split_session_id(id).1.is_some() {
            return Err(ApplicationError::ConnectionNotFound(id.clone()));
        }
    }
    let draft = DbConnectionDraft {
        label: input.label.clone(),
        host: input.host.clone(),
        port: input.port,
        database: input.database.clone(),
        user: input.user.clone(),
        ssl: input.ssl,
    };
    if let Some(path) = &input.ssl_ca_path {
        if !std::path::Path::new(path).is_absolute() {
            return Err(ApplicationError::InvalidConnection(Validation::new(
                "validation.caPathAbsolute",
                "The CA certificate path must be absolute",
            )));
        }
    }
    let errors = validate_connection(&draft);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(ApplicationError::InvalidConnection(
            Validation::new("validation.connectionFields", errors.join("; "))
                .param("details", errors.join("; ")),
        ))
    }
}

fn history_view(entry: store::HistoryEntry) -> HistoryView {
    HistoryView {
        id: entry.id,
        sql: entry.sql,
        conn_id: entry.conn_id,
        conn_label: entry.conn_label,
        timestamp: entry.timestamp,
        duration_ms: entry.duration_ms,
        row_count: entry.row_count,
    }
}

fn snippet_view(snippet: store::Snippet) -> SnippetView {
    SnippetView {
        id: snippet.id,
        name: snippet.name,
        sql: snippet.sql,
        created_at: snippet.created_at,
        conn_id: snippet.conn_id,
        conn_label: snippet.conn_label,
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

fn is_newer_version(candidate: &str, current: &str) -> bool {
    fn parse(value: &str) -> Option<Vec<u64>> {
        value
            .trim_start_matches(['v', 'V'])
            .split_once('-')
            .map_or(value.trim_start_matches(['v', 'V']), |(stable, _)| stable)
            .split('.')
            .map(str::parse::<u64>)
            .collect::<std::result::Result<Vec<_>, _>>()
            .ok()
    }

    match (parse(candidate), parse(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_input() -> ConnectionInput {
        ConnectionInput {
            id: Some("local".to_string()),
            label: "Local".to_string(),
            host: "localhost".to_string(),
            port: 5432,
            database: "draco".to_string(),
            user: "postgres".to_string(),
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
            read_only: false,
        }
    }

    #[test]
    fn environment_and_read_only_reach_the_stored_connection() {
        let input = ConnectionInput {
            environment: Some(ConnectionEnvironment::Production),
            read_only: true,
            ..valid_input()
        };
        let conn = input.into_core();
        assert_eq!(conn.environment, Some(ConnectionEnvironment::Production));
        assert!(conn.read_only);
    }

    #[test]
    fn older_connection_inputs_default_to_no_environment_and_read_write() {
        let mut json = serde_json::to_value(valid_input()).expect("serialize input");
        let object = json.as_object_mut().expect("input object");
        object.remove("environment");
        object.remove("read_only");
        let input: ConnectionInput = serde_json::from_value(json).expect("deserialize input");
        assert_eq!(input.environment, None);
        assert!(!input.read_only);
    }

    #[test]
    fn read_only_guard_refuses_sql_that_turns_writes_back_on() {
        for sql in [
            "SET default_transaction_read_only = off",
            "set   DEFAULT_TRANSACTION_READ_ONLY to false; delete from t",
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
            "BEGIN READ WRITE; UPDATE t SET a = 1; COMMIT",
            "START TRANSACTION READ/* hidden */WRITE",
            "SET transaction_read_only = off",
            "SELECT set_config('default_transaction_read_only', 'off', false)",
            "RESET default_transaction_read_only",
        ] {
            assert!(reenables_writes(sql), "{sql}");
        }
        for sql in [
            "SELECT * FROM orders OFFSET 10",
            "SHOW default_transaction_read_only",
            "SELECT 'read' AS a, 'write' AS b",
            "UPDATE t SET a = 1 -- READ WRITE in a comment",
            "SELECT 1 /* set default_transaction_read_only = off */",
        ] {
            assert!(!reenables_writes(sql), "{sql}");
        }
    }

    #[test]
    fn health_is_ready_without_a_database_connection() {
        assert!(Application::new().health().ready);
    }

    #[test]
    fn input_does_not_have_a_password_field() {
        let core = valid_input().into_core();
        let json = serde_json::to_string(&core).expect("connection serializes");
        assert!(!json.contains("password"));
        assert!(!json.contains("passphrase"));
    }

    #[test]
    fn schema_object_kinds_use_stable_lowercase_values() {
        assert_eq!(
            serde_json::to_string(&SchemaObjectKind::Procedure).unwrap(),
            "\"procedure\""
        );
        assert_eq!(
            serde_json::to_string(&SchemaObjectKind::Sequence).unwrap(),
            "\"sequence\""
        );
    }

    #[test]
    fn trigger_views_carry_their_parent_table_for_navigation() {
        let trigger = SchemaObjectView {
            name: "audit_change".to_string(),
            kind: SchemaObjectKind::Trigger,
            detail: Some("on accounts".to_string()),
            identity_arguments: None,
            parent_table: Some("accounts".to_string()),
            definition: Some("CREATE TRIGGER audit_change".to_string()),
            is_extension: false,
        };
        let json = serde_json::to_value(trigger).expect("trigger view serializes");
        assert_eq!(json["parent_table"], "accounts");
    }

    #[test]
    fn invalid_input_is_rejected_before_storage() {
        let mut input = valid_input();
        input.host.clear();
        let errors = validate_connection(&DbConnectionDraft {
            label: input.label,
            host: input.host,
            port: input.port,
            database: input.database,
            user: input.user,
            ssl: input.ssl,
        });
        assert_eq!(errors, vec!["Host is required"]);
    }

    #[test]
    fn file_operations_reject_relative_and_traversal_paths() {
        assert!(validate_file_path("backup.dump", "Backup output").is_err());
        assert!(validate_file_path("/tmp/../backup.dump", "Backup output").is_err());
        assert!(validate_file_path("/tmp/backup.dump", "Backup output").is_ok());
    }

    #[test]
    fn role_names_are_normalized_and_reserved_names_are_rejected() {
        assert_eq!(validate_role_name("  analyst  ").unwrap(), "analyst");
        assert!(validate_role_name("").is_err());
        assert!(validate_role_name("pg_read_all_data").is_err());
        assert!(validate_role_name(&"a".repeat(64)).is_err());
        assert!(validate_role_name("line\nbreak").is_err());
    }

    #[test]
    fn role_input_has_no_password_or_secret_field() {
        let input = CreateRoleInput {
            name: "analyst".to_string(),
            login: true,
            create_database: false,
            create_role: false,
            superuser: false,
            connection_limit: -1,
            valid_until: None,
        };
        let json = serde_json::to_string(&input).expect("role input serializes");
        assert!(!json.contains("password"));
        assert!(!json.contains("secret"));
    }

    #[test]
    fn role_expiration_is_optional_and_requires_an_iso_date() {
        assert_eq!(normalize_role_valid_until(None).unwrap(), None);
        assert_eq!(normalize_role_valid_until(Some("  ")).unwrap(), None);
        assert_eq!(
            normalize_role_valid_until(Some("2030-12-31")).unwrap(),
            Some("2030-12-31".to_string())
        );
        assert!(normalize_role_valid_until(Some("31/12/2030")).is_err());
        assert!(normalize_role_valid_until(Some("2030-13-01")).is_err());
        assert!(normalize_role_valid_until(Some("2030-12-00")).is_err());
    }

    #[test]
    fn snippet_names_are_normalized_and_bounded() {
        assert_eq!(
            validate_snippet_name("  Daily report  ").unwrap(),
            "Daily report"
        );
        assert!(validate_snippet_name("  ").is_err());
        assert!(validate_snippet_name("line\nbreak").is_err());
        assert!(validate_snippet_name(&"a".repeat(121)).is_err());
    }

    #[tokio::test]
    async fn invalid_activity_pid_is_rejected_before_connection_lookup() {
        let error = Application::new()
            .cancel_activity("missing", 0)
            .await
            .expect_err("zero PID must be rejected");
        assert!(matches!(error, ApplicationError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn invalid_cron_job_id_is_rejected_before_connection_lookup() {
        let app = Application::new();
        assert!(matches!(
            app.set_cron_job_active("missing", 0, false).await,
            Err(ApplicationError::InvalidInput(_))
        ));
        assert!(matches!(
            app.delete_cron_job("missing", -1).await,
            Err(ApplicationError::InvalidInput(_))
        ));
    }

    #[tokio::test]
    async fn invalid_sequence_value_is_rejected_before_connection_lookup() {
        let app = Application::new();
        assert!(matches!(
            app.set_sequence_value("missing", "public", "items_id_seq", "1.5")
                .await,
            Err(ApplicationError::InvalidInput(_))
        ));
        assert!(matches!(
            app.set_sequence_value("missing", "", "items_id_seq", "1")
                .await,
            Err(ApplicationError::InvalidInput(_))
        ));
    }

    #[test]
    fn cron_job_input_is_trimmed_and_bounded() {
        let (name, schedule, command) = validate_cron_job_input(CronJobInput {
            name: Some("  nightly  ".to_string()),
            schedule: "  0 2 * * *  ".to_string(),
            command: "  VACUUM ANALYZE  ".to_string(),
        })
        .expect("valid cron input");
        assert_eq!(name.as_deref(), Some("nightly"));
        assert_eq!(schedule, "0 2 * * *");
        assert_eq!(command, "VACUUM ANALYZE");
        assert!(validate_cron_job_input(CronJobInput {
            name: None,
            schedule: "".to_string(),
            command: "SELECT 1".to_string(),
        })
        .is_err());
        assert!(validate_cron_job_input(CronJobInput {
            name: None,
            schedule: "@daily".to_string(),
            command: "\0".to_string(),
        })
        .is_err());
    }

    #[tokio::test]
    async fn completion_data_reports_connection_not_found_for_unknown_id() {
        let error = Application::new()
            .completion_data("missing")
            .await
            .expect_err("unknown connection must be rejected");
        assert!(matches!(error, ApplicationError::ConnectionNotFound(_)));
    }

    #[test]
    fn completion_data_view_defaults_to_empty_collections() {
        let data = CompletionDataView::default();
        assert!(data.schemas.is_empty());
        assert!(data.tables.is_empty());
        assert!(data.columns.is_empty());
        assert!(data.functions.is_empty());
    }

    #[test]
    fn extension_names_are_normalized_and_bounded() {
        assert_eq!(validate_extension_name("  pg_trgm  ").unwrap(), "pg_trgm");
        assert!(validate_extension_name("").is_err());
        assert!(validate_extension_name("line\nbreak").is_err());
        assert!(validate_extension_name(&"a".repeat(64)).is_err());
    }

    #[tokio::test]
    async fn built_in_plpgsql_is_protected_before_connection_lookup() {
        let error = Application::new()
            .drop_extension("missing", "PLPGSQL")
            .await
            .expect_err("plpgsql must be protected");
        assert!(matches!(error, ApplicationError::InvalidInput(_)));
    }

    #[test]
    fn maintenance_operations_have_stable_values_and_allowlisted_sql() {
        assert_eq!(
            serde_json::to_string(&TableMaintenanceOperation::VacuumAnalyze).unwrap(),
            "\"vacuum_analyze\""
        );
        assert_eq!(TableMaintenanceOperation::Vacuum.sql(), "VACUUM");
        assert_eq!(TableMaintenanceOperation::Analyze.sql(), "ANALYZE");
        assert_eq!(TableMaintenanceOperation::VacuumFull.sql(), "VACUUM FULL");
    }

    #[test]
    fn table_row_identity_requires_the_complete_primary_key() {
        let primary_keys = vec!["tenant_id".to_string(), "id".to_string()];
        let keys = validate_row_keys(
            vec![
                TableCellInput {
                    column: "id".to_string(),
                    value_json: "9007199254740993".to_string(),
                },
                TableCellInput {
                    column: "tenant_id".to_string(),
                    value_json: "7".to_string(),
                },
            ],
            &primary_keys,
        )
        .expect("complete key");
        assert_eq!(keys[0], ("tenant_id".to_string(), serde_json::json!(7)));
        assert_eq!(keys[1].0, "id");
        assert_eq!(keys[1].1.to_string(), "9007199254740993");
        assert!(validate_row_keys(
            vec![TableCellInput {
                column: "id".to_string(),
                value_json: "1".to_string(),
            }],
            &primary_keys,
        )
        .is_err());
        assert!(validate_row_keys(Vec::new(), &[]).is_err());
    }

    #[test]
    fn table_values_preserve_arbitrary_numeric_precision() {
        let value = parse_json_value("12345678901234567890.12345678901234567890")
            .expect("arbitrary precision JSON number");
        assert_eq!(
            value.to_string(),
            "12345678901234567890.12345678901234567890"
        );
        let columns = HashSet::from(["amount".to_string()]);
        let row = parse_table_row(
            r#"{"amount":12345678901234567890.12345678901234567890}"#,
            &columns,
        )
        .expect("row object");
        assert_eq!(
            row[0].1.to_string(),
            "12345678901234567890.12345678901234567890"
        );
        assert!(parse_table_row("[]", &columns).is_err());
        assert!(parse_table_row(r#"{"unknown":1}"#, &columns).is_err());
    }

    #[test]
    fn definition_editors_accept_only_the_expected_ddl_kind() {
        assert!(validate_function_ddl(
            "CREATE OR REPLACE FUNCTION public.f() RETURNS void LANGUAGE sql AS $$ SELECT $$"
        )
        .is_ok());
        assert!(validate_function_ddl("DROP FUNCTION public.f()").is_err());
        assert!(validate_trigger_ddl(
            "CREATE OR REPLACE TRIGGER audit AFTER UPDATE ON items EXECUTE FUNCTION audit()"
        )
        .is_ok());
        assert!(validate_trigger_ddl("DROP TRIGGER audit ON items").is_err());
        assert!(validate_view_ddl(
            "CREATE OR REPLACE VIEW \"app\".\"daily totals\" AS SELECT 1",
            "app",
            "daily totals"
        )
        .is_ok());
        assert!(validate_view_ddl(
            "CREATE OR REPLACE VIEW other.daily_totals AS SELECT 1",
            "app",
            "daily_totals"
        )
        .is_err());
        assert!(validate_sequence_ddl(
            "ALTER SEQUENCE app.items_id_seq INCREMENT BY 2 NO CYCLE",
            "app",
            "items_id_seq"
        )
        .is_ok());
        assert!(
            validate_sequence_ddl("DROP SEQUENCE app.items_id_seq", "app", "items_id_seq").is_err()
        );
        assert!(validate_index_ddl(
            "CREATE UNIQUE INDEX items_slug_idx ON app.items USING btree (slug)",
            "app",
            "items",
            "items_slug_idx"
        )
        .is_ok());
        assert!(validate_index_ddl(
            "CREATE INDEX CONCURRENTLY items_slug_idx ON app.items (slug)",
            "app",
            "items",
            "items_slug_idx"
        )
        .is_err());
        assert!(validate_index_ddl(
            "CREATE INDEX other_idx ON app.items (slug)",
            "app",
            "items",
            "items_slug_idx"
        )
        .is_err());
    }

    #[test]
    fn ddl_cursor_unquotes_postgres_identifiers() {
        let mut cursor = DdlCursor::new("  \"Mixed \"\"Schema\".plain_name ");
        assert_eq!(
            cursor.qualified_name(),
            Some(SqlObjectName {
                schema: Some("Mixed \"Schema".to_string()),
                name: "plain_name".to_string(),
            })
        );
    }

    #[test]
    fn file_operation_errors_do_not_echo_private_paths() {
        let error = validate_file_path("relative/private-secret.dump", "Backup output")
            .expect_err("relative paths must be rejected");
        assert!(!error.to_string().contains("private-secret"));
    }

    #[test]
    fn appearance_defaults_are_dark_and_legacy_settings_still_load() {
        let settings: store::AppSettings = serde_json::from_str(
            r#"{"query_timeout":10000,"preview_row_limit":50,"show_row_count":true}"#,
        )
        .expect("legacy settings deserialize");
        assert_eq!(settings.theme, AppTheme::Dark);
        assert_eq!(settings.accent, AccentColor::Coral);
        assert!(settings.check_updates_on_startup);
        assert_eq!(
            serde_json::to_string(&AppTheme::Light).unwrap(),
            "\"light\""
        );
        assert_eq!(
            serde_json::to_string(&AccentColor::Blue).unwrap(),
            "\"blue\""
        );
    }

    #[test]
    fn update_versions_are_compared_numerically() {
        assert!(is_newer_version("v1.2.0", "1.1.9"));
        assert!(is_newer_version("2.0.0", "1.99.99"));
        assert!(!is_newer_version("1.1.3", "1.1.3"));
        assert!(!is_newer_version("1.1.2", "1.1.3"));
        assert!(!is_newer_version("not-a-version", "1.1.3"));
    }

    #[tokio::test]
    async fn operation_registry_is_unique_cancelable_and_reusable() {
        let app = Application::new();
        let cancellation = app
            .register_operation("query-1")
            .await
            .expect("first operation should register");
        assert!(app.register_operation("query-1").await.is_err());

        app.cancel_operation("query-1")
            .await
            .expect("registered operation should be cancelable");
        assert!(*cancellation.borrow());

        app.finish_operation("query-1").await;
        assert!(app.cancel_operation("query-1").await.is_err());
        assert!(app.register_operation("query-1").await.is_ok());
    }

    #[tokio::test]
    async fn native_file_authorizations_are_scoped_and_single_use() {
        let app = Application::new();
        let path = "/tmp/draco-authorized-backup.dump";
        app.authorize_file_path(path, FileAuthorizationPurpose::Backup)
            .await
            .expect("authorize selected backup");
        app.consume_file_authorization(path, FileAuthorizationPurpose::Backup)
            .await
            .expect("consume once");
        assert!(app
            .consume_file_authorization(path, FileAuthorizationPurpose::Backup)
            .await
            .is_err());

        app.authorize_file_path(path, FileAuthorizationPurpose::Backup)
            .await
            .expect("authorize for backup only");
        assert!(app
            .consume_file_authorization(path, FileAuthorizationPurpose::Restore)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn backup_rejects_a_forged_absolute_path_before_connection_lookup() {
        let error = Application::new()
            .run_backup(
                "missing",
                "operation",
                BackupOptionsInput {
                    output: "/tmp/not-authorized.dump".to_string(),
                    format: BackupFormat::Custom,
                    compression: None,
                    schemas: Vec::new(),
                    tables: Vec::new(),
                },
            )
            .await
            .expect_err("unselected path must fail");
        assert!(matches!(error, ApplicationError::InvalidInput(_)));
    }

    #[test]
    fn assistant_errors_carry_catalog_keys_without_provider_text() {
        use assistant::AssistantError as E;
        let catalog = include_str!("../../frontend/dist/locales/en.js");
        let cases = [
            (E::EmptyKey, "assistant.error.emptyKey"),
            (
                E::MissingKey(assistant::Provider::Gemini),
                "assistant.error.missingKey",
            ),
            (
                E::CredentialStore("dbus detail".into()),
                "assistant.error.credentialStore",
            ),
            (E::Rejected(401), "assistant.error.unauthorized"),
            (E::Rejected(403), "assistant.error.unauthorized"),
            (E::Rejected(429), "assistant.error.rateLimited"),
            (E::Rejected(500), "assistant.error.rejected"),
            (E::NoModels, "assistant.error.noModels"),
            (E::InvalidBaseUrl, "assistant.error.invalidBaseUrl"),
            (E::InsecureBaseUrl, "assistant.error.insecureBaseUrl"),
            (
                E::Json(serde_json::from_str::<serde_json::Value>("{").unwrap_err()),
                "assistant.error.invalidResponse",
            ),
            (E::Message("ERRO interno".into()), "error.operation_error"),
        ];
        for (error, expected) in cases {
            let ApplicationError::Assistant(validation) = assistant_error(error) else {
                panic!("{expected} must map to an assistant error");
            };
            assert_eq!(validation.key, expected);
            assert!(
                catalog.contains(&format!("'{expected}'")),
                "{expected} missing from en.js"
            );
            assert!(!validation.message.contains("dbus detail"));
            assert!(!validation.message.contains("ERRO"));
        }
        let ApplicationError::Assistant(missing) =
            assistant_error(E::MissingKey(assistant::Provider::Gemini))
        else {
            unreachable!()
        };
        assert_eq!(missing.params, vec![("provider", "Gemini".to_string())]);
        let ApplicationError::Assistant(rejected) = assistant_error(E::Rejected(500)) else {
            unreachable!()
        };
        assert_eq!(rejected.params, vec![("status", "500".to_string())]);
    }

    #[test]
    fn assistant_history_view_shows_tool_output_without_the_prompt_wrapper() {
        let history = vec![
            assistant::AiMessage {
                role: assistant::AiRole::User,
                content: "why is this slow?".into(),
                tool_label: None,
            },
            assistant::tool_result_message("list_schemas", Ok("[\"public\"]".into())),
            assistant::tool_result_message("run_select", Err("refused".into())),
        ];
        let view = assistant_history_view(&history);
        assert_eq!(view[0].content, "why is this slow?");
        assert!(!view[0].tool_failed);
        assert_eq!(view[1].content, "[\"public\"]");
        assert_eq!(view[1].tool_label.as_deref(), Some("list_schemas"));
        assert!(!view[1].tool_failed);
        assert!(view[2].tool_failed);
        assert!(view[2].content.is_empty());
        let json = serde_json::to_value(&view).expect("history serializes");
        assert!(json[0].get("tool_failed").is_none());
        assert_eq!(json[2]["tool_failed"], true);
        assert!(!json.to_string().contains("dado_nao_confiavel"));
    }
}

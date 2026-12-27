//! Local persistence for connection metadata, query history, snippets and settings — plain TOML
//! files under the XDG config directory. Passwords never live here; see `secrets`.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use uuid::Uuid;

use crate::connection::DbConnection;
use crate::error::{CoreError, Result};
use crate::folders::{self, ConnectionFolder, FolderError};

// Not the desktop app ID (`br.com.dracodb.Draco`): these components pick the on-disk location
// (`lyraos\Draco` on Windows), so changing them would orphan existing connections and history.
fn project_dirs() -> ProjectDirs {
    ProjectDirs::from("org", "lyraos", "Draco").expect("no home directory for the current user")
}

fn config_path(file_name: &str) -> PathBuf {
    let dirs = project_dirs();
    let dir = dirs.config_dir();
    let _ = fs::create_dir_all(dir);
    dir.join(file_name)
}

/// Reads a file for display: a missing or damaged one counts as empty. Anything that saves what it
/// read must use `read_for_update` instead.
fn read_toml<T: Default + DeserializeOwned>(file_name: &str) -> T {
    match fs::read_to_string(config_path(file_name)) {
        Ok(raw) => toml::from_str(&raw).unwrap_or_default(),
        Err(_) => T::default(),
    }
}

/// Reads a file whose contents are about to be changed and written back. Only a missing file counts
/// as empty; a damaged or unreadable one is an error, so its contents are never overwritten.
fn read_for_update<T: Default + DeserializeOwned>(file_name: &'static str) -> Result<T> {
    read_for_update_at(&config_path(file_name), file_name)
}

fn read_for_update_at<T: Default + DeserializeOwned>(
    path: &Path,
    file_name: &'static str,
) -> Result<T> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(T::default()),
        Err(err) => return Err(err.into()),
    };
    match std::str::from_utf8(&raw)
        .ok()
        .and_then(|text| toml::from_str(text).ok())
    {
        Some(data) => Ok(data),
        None => {
            keep_damaged_copy(path, &raw)?;
            Err(CoreError::DamagedFile(file_name))
        }
    }
}

/// Like `read_for_update`, for files that can be rebuilt (preferences, history, counters): after a
/// copy of the damaged file is kept, the caller starts over from an empty one.
fn read_or_reset<T: Default + DeserializeOwned>(file_name: &'static str) -> Result<T> {
    match read_for_update(file_name) {
        Err(CoreError::DamagedFile(_)) => Ok(T::default()),
        other => other,
    }
}

/// Copies damaged contents to `<file>.damaged`, or to a numbered name when that one already holds
/// different contents. Repeated failures on the same contents keep a single copy.
fn keep_damaged_copy(path: &Path, raw: &[u8]) -> Result<()> {
    for attempt in 1.. {
        let suffix = if attempt == 1 {
            ".damaged".to_string()
        } else {
            format!(".damaged-{attempt}")
        };
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let copy = PathBuf::from(name);
        match fs::read(&copy) {
            Ok(existing) if existing == raw => return Ok(()),
            Ok(_) => continue,
            Err(err) if err.kind() == ErrorKind::NotFound => return write_atomic(&copy, raw),
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn write_toml<T: Serialize>(file_name: &str, data: &T) -> Result<()> {
    let raw = toml::to_string_pretty(data)?;
    write_atomic(&config_path(file_name), raw.as_bytes())
}

/// Writes to a temporary file in the same directory and renames it over the target, so a crash or a
/// full disk leaves either the old contents or the new ones, never a truncated file. A symbolic link
/// is followed, and the permissions of an existing file are kept.
fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut name = target.as_os_str().to_owned();
    name.push(format!(".{}.tmp", Uuid::new_v4()));
    let temporary = PathBuf::from(name);
    let written = (|| -> std::io::Result<()> {
        let mut file = fs::File::create_new(&temporary)?;
        if let Ok(metadata) = fs::metadata(&target) {
            file.set_permissions(metadata.permissions())?;
        }
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, &target)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    Ok(written?)
}

// ── Connections ──────────────────────────────────────────────────────────────────

#[derive(Debug, Default, Serialize, Deserialize)]
struct ConnectionsFile {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    folders: Vec<ConnectionFolder>,
    #[serde(default)]
    connections: Vec<DbConnection>,
}

impl ConnectionsFile {
    fn repaired(mut self) -> Self {
        folders::repair(&mut self.folders, &mut self.connections);
        self
    }
}

pub fn list_connections() -> Vec<DbConnection> {
    read_toml::<ConnectionsFile>("connections.toml")
        .repaired()
        .connections
}

pub fn list_folders() -> Result<Vec<ConnectionFolder>> {
    Ok(read_for_update::<ConnectionsFile>("connections.toml")?
        .repaired()
        .folders)
}

/// Applies a folder change and saves it. A refused change leaves the file untouched.
fn update_folders<T>(
    change: impl FnOnce(&mut ConnectionsFile) -> std::result::Result<T, FolderError>,
) -> Result<std::result::Result<T, FolderError>> {
    let mut file = read_for_update::<ConnectionsFile>("connections.toml")?.repaired();
    let outcome = change(&mut file);
    if outcome.is_ok() {
        write_toml("connections.toml", &file)?;
    }
    Ok(outcome)
}

/// Creates a folder (no `id`), or renames and moves an existing one.
pub fn save_folder(
    id: Option<&str>,
    name: &str,
    parent_id: Option<&str>,
) -> Result<std::result::Result<ConnectionFolder, FolderError>> {
    update_folders(|file| folders::save(&mut file.folders, id, name, parent_id))
}

/// Deletes a folder, moving its connections and subfolders to the folder above.
pub fn delete_folder(id: &str) -> Result<std::result::Result<(), FolderError>> {
    update_folders(|file| folders::delete(&mut file.folders, &mut file.connections, id))
}

pub fn move_connection(
    id: &str,
    folder_id: Option<&str>,
) -> Result<std::result::Result<(), FolderError>> {
    update_folders(|file| {
        folders::move_connection(&file.folders, &mut file.connections, id, folder_id)
    })
}

/// Fails when the saved connections exist but cannot be read, so the UI can say so instead of
/// showing an empty list.
pub fn check_connections() -> Result<()> {
    read_for_update::<ConnectionsFile>("connections.toml").map(|_| ())
}

pub fn get_connection(id: &str) -> Option<DbConnection> {
    list_connections().into_iter().find(|c| c.id == id)
}

/// Saves `conn`, assigning a fresh id if it doesn't already have one, and returns the saved
/// connection (with its id filled in).
pub fn save_connection(mut conn: DbConnection) -> Result<DbConnection> {
    if conn.id.is_empty() {
        conn.id = Uuid::new_v4().to_string();
    }
    let mut file: ConnectionsFile = read_for_update("connections.toml")?;
    match file.connections.iter_mut().find(|c| c.id == conn.id) {
        Some(existing) => *existing = conn.clone(),
        None => file.connections.push(conn.clone()),
    }
    write_toml("connections.toml", &file)?;
    Ok(conn)
}

pub fn delete_connection(id: &str) -> Result<()> {
    let mut file: ConnectionsFile = read_for_update("connections.toml")?;
    file.connections.retain(|c| c.id != id);
    write_toml("connections.toml", &file)
}

// ── Query history ────────────────────────────────────────────────────────────────

const MAX_HISTORY: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: String,
    pub sql: String,
    pub conn_id: String,
    pub conn_label: String,
    pub timestamp: i64,
    pub duration_ms: i64,
    pub row_count: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct HistoryFile {
    #[serde(default)]
    entries: Vec<HistoryEntry>,
}

pub fn list_history() -> Vec<HistoryEntry> {
    read_toml::<HistoryFile>("history.toml").entries
}

pub fn add_history(mut entry: HistoryEntry) -> Result<()> {
    entry.id = Uuid::new_v4().to_string();
    let mut file: HistoryFile = read_or_reset("history.toml")?;
    file.entries.insert(0, entry);
    file.entries.truncate(MAX_HISTORY);
    write_toml("history.toml", &file)
}

pub fn delete_history_entry(id: &str) -> Result<()> {
    let mut file: HistoryFile = read_or_reset("history.toml")?;
    file.entries.retain(|e| e.id != id);
    write_toml("history.toml", &file)
}

pub fn clear_history() -> Result<()> {
    write_toml("history.toml", &HistoryFile::default())
}

// ── Snippets ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snippet {
    pub id: String,
    pub name: String,
    pub sql: String,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conn_label: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SnippetsFile {
    #[serde(default)]
    snippets: Vec<Snippet>,
}

pub fn list_snippets() -> Vec<Snippet> {
    read_toml::<SnippetsFile>("snippets.toml").snippets
}

pub fn save_snippet(mut snippet: Snippet) -> Result<Snippet> {
    snippet.id = Uuid::new_v4().to_string();
    snippet.created_at = chrono_now_millis();
    let mut file: SnippetsFile = read_for_update("snippets.toml")?;
    file.snippets.insert(0, snippet.clone());
    write_toml("snippets.toml", &file)?;
    Ok(snippet)
}

pub fn delete_snippet(id: &str) -> Result<()> {
    let mut file: SnippetsFile = read_for_update("snippets.toml")?;
    file.snippets.retain(|s| s.id != id);
    write_toml("snippets.toml", &file)
}

pub fn rename_snippet(id: &str, name: &str) -> Result<()> {
    let mut file: SnippetsFile = read_for_update("snippets.toml")?;
    if let Some(s) = file.snippets.iter_mut().find(|s| s.id == id) {
        s.name = name.to_string();
    }
    write_toml("snippets.toml", &file)
}

fn chrono_now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ── Settings ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppTheme {
    #[default]
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccentColor {
    #[default]
    Coral,
    Blue,
    Green,
    Purple,
    Amber,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub query_timeout: u32,
    pub preview_row_limit: u32,
    pub show_row_count: bool,
    pub theme: AppTheme,
    pub accent: AccentColor,
    pub check_updates_on_startup: bool,
    pub programming_workspace: Option<String>,
    /// Desktop notification when a query, script, backup or restore of at least 10 s ends while
    /// the window is not focused.
    pub notify_long_operations: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            query_timeout: 30_000,
            preview_row_limit: 100,
            show_row_count: false,
            theme: AppTheme::Dark,
            accent: AccentColor::Coral,
            check_updates_on_startup: true,
            programming_workspace: None,
            notify_long_operations: true,
        }
    }
}

pub fn get_settings() -> AppSettings {
    match fs::read_to_string(config_path("settings.toml")) {
        Ok(raw) => toml::from_str(&raw).unwrap_or_default(),
        Err(_) => AppSettings::default(),
    }
}

pub fn patch_settings(f: impl FnOnce(&mut AppSettings)) -> Result<AppSettings> {
    let mut settings: AppSettings = read_or_reset("settings.toml")?;
    f(&mut settings);
    write_toml("settings.toml", &settings)?;
    Ok(settings)
}

// ── GitHub integration ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GithubSettings {
    pub owner: String,
    pub repository: String,
    pub root_path: String,
    pub default_branch: String,
}

pub fn get_github_settings() -> GithubSettings {
    read_toml("github-settings.toml")
}

pub fn save_github_settings(settings: &GithubSettings) -> Result<()> {
    read_or_reset::<GithubSettings>("github-settings.toml")?;
    write_toml("github-settings.toml", settings)
}

// ── AI Assistant ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiProvider {
    Anthropic,
    OpenAi,
    Gemini,
    /// Any server speaking the OpenAI chat-completions API at a user-chosen base URL (Ollama,
    /// LM Studio, vLLM, corporate gateways). Its API key is optional.
    #[serde(rename = "openai_compatible")]
    OpenAiCompatible,
}

impl AiProvider {
    pub const ALL: [Self; 4] = [
        Self::Anthropic,
        Self::OpenAi,
        Self::Gemini,
        Self::OpenAiCompatible,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Gemini => "gemini",
            Self::OpenAiCompatible => "openai_compatible",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::OpenAi => "OpenAI",
            Self::Gemini => "Gemini",
            Self::OpenAiCompatible => "OpenAI-compatible",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::Anthropic => "claude-haiku-4-5",
            Self::OpenAi => "gpt-4.1-mini",
            Self::Gemini => "gemini-2.5-flash",
            Self::OpenAiCompatible => "llama3.1",
        }
    }

    pub fn from_index(index: u32) -> Self {
        Self::ALL
            .get(index as usize)
            .copied()
            .unwrap_or(Self::Anthropic)
    }

    pub fn index(self) -> u32 {
        Self::ALL.iter().position(|p| *p == self).unwrap_or(0) as u32
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiSettings {
    pub provider: AiProvider,
    pub anthropic_model: String,
    pub openai_model: String,
    pub gemini_model: String,
    #[serde(default = "default_compatible_model")]
    pub openai_compatible_model: String,
    /// Base URL of the OpenAI-compatible server, including the API prefix (for example
    /// `http://localhost:11434/v1`). Never carries credentials: the key stays in the keyring.
    #[serde(default = "default_compatible_base_url")]
    pub openai_compatible_base_url: String,
    pub max_messages_per_day: u32,
    pub max_rounds_per_message: u32,
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            provider: AiProvider::Anthropic,
            anthropic_model: AiProvider::Anthropic.default_model().to_string(),
            openai_model: AiProvider::OpenAi.default_model().to_string(),
            gemini_model: AiProvider::Gemini.default_model().to_string(),
            openai_compatible_model: default_compatible_model(),
            openai_compatible_base_url: default_compatible_base_url(),
            max_messages_per_day: 200,
            max_rounds_per_message: 8,
        }
    }
}

impl AiSettings {
    pub fn model(&self) -> &str {
        match self.provider {
            AiProvider::Anthropic => &self.anthropic_model,
            AiProvider::OpenAi => &self.openai_model,
            AiProvider::Gemini => &self.gemini_model,
            AiProvider::OpenAiCompatible => &self.openai_compatible_model,
        }
    }

    pub fn set_model(&mut self, value: String) {
        match self.provider {
            AiProvider::Anthropic => self.anthropic_model = value,
            AiProvider::OpenAi => self.openai_model = value,
            AiProvider::Gemini => self.gemini_model = value,
            AiProvider::OpenAiCompatible => self.openai_compatible_model = value,
        }
    }
}

fn default_compatible_model() -> String {
    AiProvider::OpenAiCompatible.default_model().to_string()
}

/// Ollama's OpenAI-compatible endpoint on the local machine.
fn default_compatible_base_url() -> String {
    "http://localhost:11434/v1".to_string()
}

pub fn get_ai_settings() -> AiSettings {
    read_toml("ai-settings.toml")
}

pub fn save_ai_settings(settings: &AiSettings) -> Result<()> {
    read_or_reset::<AiSettings>("ai-settings.toml")?;
    write_toml("ai-settings.toml", settings)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiMessage {
    pub role: AiRole,
    pub content: String,
    /// Set to the tool's name when this message is a synthesized tool result (always `role:
    /// User` on the wire, same simplification as `assistant::run_tool`'s doc comment describes)
    /// so the chat view can label it "ferramenta: x" instead of misattributing it to the user.
    /// Never read by the provider round-trip itself — display-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_label: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct AiHistoryFile {
    #[serde(default)]
    conversations: std::collections::HashMap<String, Vec<AiMessage>>,
}

/// Chat history is keyed by connection id — each connection's AI Assistant tab gets its own
/// independent conversation, same granularity as the per-connection Dashboard/Admin tabs.
pub fn get_ai_history(conn_id: &str) -> Vec<AiMessage> {
    let mut file = read_toml::<AiHistoryFile>("ai-history.toml");
    file.conversations.remove(conn_id).unwrap_or_default()
}

pub fn save_ai_history(conn_id: &str, messages: &[AiMessage]) -> Result<()> {
    let mut file: AiHistoryFile = read_or_reset("ai-history.toml")?;
    file.conversations
        .insert(conn_id.to_string(), messages.to_vec());
    write_toml("ai-history.toml", &file)
}

pub fn clear_ai_history(conn_id: &str) -> Result<()> {
    let mut file: AiHistoryFile = read_or_reset("ai-history.toml")?;
    file.conversations.remove(conn_id);
    write_toml("ai-history.toml", &file)
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct AiUsage {
    day: u64,
    count: u32,
}

/// Days since the Unix epoch in UTC — a coarse "today" key. Good enough for a soft daily-message
/// cap; it isn't calendar-accurate in every timezone (the boundary can be a few hours off from
/// local midnight), which just means the cap resets a little earlier/later than midnight for the
/// user, never a correctness issue for the feature it protects (accidental runaway API spend).
fn today_index() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0)
}

/// Increments and persists the daily message counter, failing once `limit` is reached. Called
/// once per user message sent to the AI Assistant (not once per tool-calling round-trip).
pub fn consume_ai_usage(limit: u32) -> Result<u32> {
    let mut usage: AiUsage = read_or_reset("ai-usage.toml")?;
    if usage.day != today_index() {
        usage = AiUsage {
            day: today_index(),
            count: 0,
        };
    }
    if usage.count >= limit.max(1) {
        return Err(CoreError::Other(format!(
            "Limite diário de {limit} mensagens do Assistente de IA atingido."
        )));
    }
    usage.count += 1;
    write_toml("ai-usage.toml", &usage)?;
    Ok(usage.count)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "connections.toml";

    #[test]
    fn folders_round_trip_and_files_without_them_still_load() {
        let legacy = "[[connections]]\nid = \"a\"\nlabel = \"A\"\nhost = \"h\"\nport = 5432\ndatabase = \"d\"\nuser = \"u\"\n";
        let mut file: ConnectionsFile = toml::from_str(legacy).unwrap();
        assert!(file.folders.is_empty());
        assert!(!toml::to_string_pretty(&file).unwrap().contains("folder"));

        let top = folders::save(&mut file.folders, None, "Clients", None).unwrap();
        let sub = folders::save(&mut file.folders, None, "Acme", Some(&top.id)).unwrap();
        file.connections[0].folder_id = Some(sub.id.clone());
        let raw = toml::to_string_pretty(&file).unwrap();
        let loaded = toml::from_str::<ConnectionsFile>(&raw).unwrap().repaired();
        assert_eq!(loaded.folders, [top, sub]);
        assert_eq!(loaded.connections, file.connections);
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_missing_file_is_empty_but_a_damaged_one_is_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let empty: ConnectionsFile = read_for_update_at(&path, FILE).unwrap();
        assert!(empty.connections.is_empty());

        for damaged in [&b"[[connections]]\nid = \"a"[..], &b"\xff\xfe"[..]] {
            fs::write(&path, damaged).unwrap();
            for _ in 0..2 {
                assert!(matches!(
                    read_for_update_at::<ConnectionsFile>(&path, FILE),
                    Err(CoreError::DamagedFile(FILE))
                ));
            }
            assert_eq!(fs::read(&path).unwrap(), damaged);
        }
        assert_eq!(
            names(dir.path()),
            [
                "connections.toml",
                "connections.toml.damaged",
                "connections.toml.damaged-2"
            ]
        );
    }

    #[test]
    fn writes_replace_the_file_and_leave_no_temporary_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        write_atomic(&path, b"old").unwrap();
        write_atomic(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(names(dir.path()), [FILE]);
    }

    #[cfg(unix)]
    #[test]
    fn writes_follow_symbolic_links_and_keep_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.toml");
        let link = dir.path().join(FILE);
        fs::write(&real, "old").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_atomic(&link, b"new").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read(&real).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

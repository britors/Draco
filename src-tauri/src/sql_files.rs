//! SQL files opened and saved through the system dialog. The webview only learns a file's name and
//! an opaque number: it can neither read nor write a path the user did not choose.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use serde::Serialize;

/// Larger files make the editor unusable; `psql` is the tool for them.
pub const MAX_SQL_FILE_BYTES: u64 = 10 * 1024 * 1024;

const BOM: &str = "\u{feff}";

#[derive(Debug)]
pub enum SqlFileError {
    TooLarge,
    NotUtf8,
    /// Another program changed or removed the file since Draco last read or wrote it.
    Changed,
    Io(io::Error),
}

impl From<io::Error> for SqlFileError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug, Clone)]
struct SqlFile {
    path: PathBuf,
    modified: Option<SystemTime>,
    crlf: bool,
    bom: bool,
}

#[derive(Debug, Serialize)]
pub struct SqlFileView {
    pub file_id: u64,
    pub name: String,
    /// Only when the file was opened, not when it was saved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

#[derive(Default)]
pub struct SqlFiles(Mutex<HashMap<u64, SqlFile>>);

impl SqlFiles {
    pub fn open(&self, path: PathBuf) -> Result<SqlFileView, SqlFileError> {
        let mut bytes = Vec::new();
        fs::File::open(&path)?
            .take(MAX_SQL_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_SQL_FILE_BYTES {
            return Err(SqlFileError::TooLarge);
        }
        let text = String::from_utf8(bytes).map_err(|_| SqlFileError::NotUtf8)?;
        let bom = text.starts_with(BOM);
        let crlf = text.contains("\r\n");
        let content = text
            .trim_start_matches(BOM)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let modified = modified(&path);
        Ok(self.remember(
            SqlFile {
                path,
                modified,
                crlf,
                bom,
            },
            Some(content),
        ))
    }

    /// Writes to a path the user has just chosen.
    pub fn save_as(&self, path: PathBuf, content: &str) -> Result<SqlFileView, SqlFileError> {
        let file = SqlFile {
            path,
            modified: None,
            crlf: false,
            bom: false,
        };
        self.write(file, content)
    }

    /// Writes again to a file opened or saved before; `None` when `file_id` is not one.
    pub fn save(&self, file_id: u64, content: &str) -> Result<Option<SqlFileView>, SqlFileError> {
        let Some(file) = self.lock().get(&file_id).cloned() else {
            return Ok(None);
        };
        if modified(&file.path) != file.modified {
            return Err(SqlFileError::Changed);
        }
        self.write(file, content).map(Some)
    }

    fn write(&self, mut file: SqlFile, content: &str) -> Result<SqlFileView, SqlFileError> {
        let mut text = if file.crlf {
            content.replace('\n', "\r\n")
        } else {
            content.to_string()
        };
        if file.bom {
            text.insert_str(0, BOM);
        }
        fs::write(&file.path, text)?;
        file.modified = modified(&file.path);
        Ok(self.remember(file, None))
    }

    fn remember(&self, file: SqlFile, content: Option<String>) -> SqlFileView {
        let name = file
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut files = self.lock();
        // The same file keeps its number, so two tabs on it see each other's writes.
        let known = files
            .iter()
            .find(|(_, known)| known.path == file.path)
            .map(|(id, _)| *id);
        let file_id = known.unwrap_or_else(|| files.keys().max().map_or(1, |last| last + 1));
        files.insert(file_id, file);
        SqlFileView {
            file_id,
            name,
            content,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, SqlFile>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|data| data.modified()).ok()
}

/// Adds `.sql` to a name typed without an extension.
pub fn with_sql_extension(path: PathBuf) -> PathBuf {
    if path.extension().is_some() {
        path
    } else {
        path.with_extension("sql")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("draco-sql-{name}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn a_file_keeps_its_line_endings_and_mark() {
        let folder = folder("endings");
        let path = folder.join("a.sql");
        fs::write(&path, "\u{feff}SELECT 1;\r\nSELECT 'ç';\r\n").unwrap();
        let files = SqlFiles::default();
        let opened = files.open(path.clone()).unwrap();
        assert_eq!(opened.name, "a.sql");
        assert_eq!(opened.content.as_deref(), Some("SELECT 1;\nSELECT 'ç';\n"));
        let saved = files.save(opened.file_id, "SELECT 2;\n").unwrap().unwrap();
        assert_eq!(saved.file_id, opened.file_id);
        assert_eq!(fs::read_to_string(&path).unwrap(), "\u{feff}SELECT 2;\r\n");
        // Saving twice in a row is not a change made by someone else.
        assert!(files.save(opened.file_id, "SELECT 3;").unwrap().is_some());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_file_changed_elsewhere_or_unknown_is_not_overwritten() {
        let folder = folder("changed");
        let path = folder.join("b.sql");
        let files = SqlFiles::default();
        let saved = files.save_as(path.clone(), "SELECT 1;").unwrap();
        let other = fs::File::options().write(true).open(&path).unwrap();
        other
            .set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();
        assert!(matches!(
            files.save(saved.file_id, "SELECT 2;"),
            Err(SqlFileError::Changed)
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "SELECT 1;");
        assert!(files.save(99, "SELECT 2;").unwrap().is_none());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn binary_and_huge_files_are_refused() {
        let folder = folder("refused");
        let binary = folder.join("c.sql");
        fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
        let files = SqlFiles::default();
        assert!(matches!(files.open(binary), Err(SqlFileError::NotUtf8)));
        let huge = folder.join("d.sql");
        fs::File::create(&huge)
            .unwrap()
            .set_len(MAX_SQL_FILE_BYTES + 1)
            .unwrap();
        assert!(matches!(files.open(huge), Err(SqlFileError::TooLarge)));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_extension_is_added_only_when_missing() {
        assert_eq!(with_sql_extension("/a/b".into()), PathBuf::from("/a/b.sql"));
        assert_eq!(
            with_sql_extension("/a/b.txt".into()),
            PathBuf::from("/a/b.txt")
        );
    }
}

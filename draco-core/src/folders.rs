//! Folders that organize the saved connections. They nest to any depth, exist only in the local
//! metadata and never affect a session.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::connection::DbConnection;

pub const MAX_FOLDER_NAME: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionFolder {
    pub id: String,
    pub name: String,
    /// The folder this one is in; absent at the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderError {
    NameRequired,
    NameTooLong,
    /// Another folder in the same place already has this name.
    DuplicateName,
    NotFound,
    /// A folder cannot be moved into itself or into one of its subfolders.
    InsideItself,
    ConnectionNotFound,
}

/// Whether `id` is `ancestor` or is somewhere below it.
fn is_within(folders: &[ConnectionFolder], id: &str, ancestor: &str) -> bool {
    let mut current = Some(id);
    // A chain longer than the list can only be a cycle.
    for _ in 0..=folders.len() {
        match current {
            Some(id) if id == ancestor => return true,
            Some(id) => {
                current = folders
                    .iter()
                    .find(|folder| folder.id == id)
                    .and_then(|folder| folder.parent_id.as_deref());
            }
            None => return false,
        }
    }
    false
}

/// Brings folders with a missing parent, or in a cycle, to the top level, and does the same with
/// connections in a missing folder. Without this an edited file could hide connections.
pub(crate) fn repair(folders: &mut [ConnectionFolder], connections: &mut [DbConnection]) {
    for index in 0..folders.len() {
        let Some(parent) = folders[index].parent_id.clone() else {
            continue;
        };
        let known = folders.iter().any(|folder| folder.id == parent);
        if !known || is_within(folders, &parent, &folders[index].id) {
            folders[index].parent_id = None;
        }
    }
    for connection in connections {
        if let Some(id) = &connection.folder_id {
            if !folders.iter().any(|folder| &folder.id == id) {
                connection.folder_id = None;
            }
        }
    }
}

/// Creates a folder (no `id`), or renames and moves an existing one.
pub(crate) fn save(
    folders: &mut Vec<ConnectionFolder>,
    id: Option<&str>,
    name: &str,
    parent_id: Option<&str>,
) -> Result<ConnectionFolder, FolderError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(FolderError::NameRequired);
    }
    if name.chars().count() > MAX_FOLDER_NAME {
        return Err(FolderError::NameTooLong);
    }
    for known in [id, parent_id].into_iter().flatten() {
        if !folders.iter().any(|folder| folder.id == known) {
            return Err(FolderError::NotFound);
        }
    }
    if let (Some(id), Some(parent)) = (id, parent_id) {
        if is_within(folders, parent, id) {
            return Err(FolderError::InsideItself);
        }
    }
    if folders.iter().any(|folder| {
        Some(folder.id.as_str()) != id
            && folder.parent_id.as_deref() == parent_id
            && folder.name.to_lowercase() == name.to_lowercase()
    }) {
        return Err(FolderError::DuplicateName);
    }
    let saved = ConnectionFolder {
        id: id.map_or_else(|| Uuid::new_v4().to_string(), str::to_string),
        name: name.to_string(),
        parent_id: parent_id.map(str::to_string),
    };
    match folders.iter_mut().find(|folder| folder.id == saved.id) {
        Some(existing) => *existing = saved.clone(),
        None => folders.push(saved.clone()),
    }
    Ok(saved)
}

/// Removes a folder and moves what was in it to the folder above; connections are never deleted.
pub(crate) fn delete(
    folders: &mut Vec<ConnectionFolder>,
    connections: &mut [DbConnection],
    id: &str,
) -> Result<(), FolderError> {
    let index = folders
        .iter()
        .position(|folder| folder.id == id)
        .ok_or(FolderError::NotFound)?;
    let parent = folders.remove(index).parent_id;
    for folder in folders.iter_mut() {
        if folder.parent_id.as_deref() == Some(id) {
            folder.parent_id.clone_from(&parent);
        }
    }
    for connection in connections {
        if connection.folder_id.as_deref() == Some(id) {
            connection.folder_id.clone_from(&parent);
        }
    }
    Ok(())
}

/// Puts a connection in a folder, or at the top level.
pub(crate) fn move_connection(
    folders: &[ConnectionFolder],
    connections: &mut [DbConnection],
    connection_id: &str,
    folder_id: Option<&str>,
) -> Result<(), FolderError> {
    if folder_id.is_some_and(|id| !folders.iter().any(|folder| folder.id == id)) {
        return Err(FolderError::NotFound);
    }
    let connection = connections
        .iter_mut()
        .find(|connection| connection.id == connection_id)
        .ok_or(FolderError::ConnectionNotFound)?;
    connection.folder_id = folder_id.map(str::to_string);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(id: &str, folder_id: Option<&str>) -> DbConnection {
        DbConnection {
            id: id.into(),
            folder_id: folder_id.map(str::to_string),
            ..DbConnection::default()
        }
    }

    /// Clients > Acme > Production
    fn nested() -> (Vec<ConnectionFolder>, [String; 3]) {
        let mut folders = Vec::new();
        let top = save(&mut folders, None, " Clients ", None).unwrap();
        let middle = save(&mut folders, None, "Acme", Some(&top.id)).unwrap();
        let bottom = save(&mut folders, None, "Production", Some(&middle.id)).unwrap();
        assert_eq!(top.name, "Clients");
        (folders, [top.id, middle.id, bottom.id])
    }

    #[test]
    fn names_are_required_limited_and_unique_only_among_siblings() {
        let (mut folders, [top, middle, _]) = nested();
        assert_eq!(
            save(&mut folders, None, "  ", None),
            Err(FolderError::NameRequired)
        );
        let long = "é".repeat(MAX_FOLDER_NAME + 1);
        assert_eq!(
            save(&mut folders, None, &long, None),
            Err(FolderError::NameTooLong)
        );
        assert_eq!(
            save(&mut folders, None, "ACME", Some(&top)),
            Err(FolderError::DuplicateName)
        );
        assert!(save(&mut folders, None, "Acme", None).is_ok());
        assert!(save(&mut folders, Some(&middle), "ACME", Some(&top)).is_ok());
    }

    #[test]
    fn a_folder_moves_with_its_subfolders_but_never_into_itself() {
        let (mut folders, [top, middle, bottom]) = nested();
        for target in [&top, &middle, &bottom] {
            assert_eq!(
                save(&mut folders, Some(&top), "Clients", Some(target)),
                Err(FolderError::InsideItself)
            );
        }
        save(&mut folders, Some(&middle), "Acme", None).unwrap();
        assert!(is_within(&folders, &bottom, &middle));
        assert!(!is_within(&folders, &bottom, &top));
        assert_eq!(
            save(&mut folders, None, "New", Some("missing")),
            Err(FolderError::NotFound)
        );
    }

    #[test]
    fn deleting_a_folder_moves_its_contents_up() {
        let (mut folders, [top, middle, bottom]) = nested();
        let mut connections = [
            connection("a", Some(&middle)),
            connection("b", Some(&bottom)),
        ];
        delete(&mut folders, &mut connections, &middle).unwrap();
        assert_eq!(connections[0].folder_id.as_ref(), Some(&top));
        assert_eq!(connections[1].folder_id.as_ref(), Some(&bottom));
        assert!(is_within(&folders, &bottom, &top));
        delete(&mut folders, &mut connections, &top).unwrap();
        assert_eq!(connections[0].folder_id, None);
        assert_eq!(
            delete(&mut folders, &mut connections, &top),
            Err(FolderError::NotFound)
        );
    }

    #[test]
    fn connections_move_only_to_existing_folders() {
        let (folders, [_, _, bottom]) = nested();
        let mut connections = [connection("a", None)];
        move_connection(&folders, &mut connections, "a", Some(&bottom)).unwrap();
        assert_eq!(connections[0].folder_id.as_ref(), Some(&bottom));
        assert_eq!(
            move_connection(&folders, &mut connections, "a", Some("missing")),
            Err(FolderError::NotFound)
        );
        assert_eq!(
            move_connection(&folders, &mut connections, "missing", None),
            Err(FolderError::ConnectionNotFound)
        );
        move_connection(&folders, &mut connections, "a", None).unwrap();
        assert_eq!(connections[0].folder_id, None);
    }

    #[test]
    fn repair_brings_unreachable_items_to_the_top_level() {
        let folder = |id: &str, parent: &str| ConnectionFolder {
            id: id.into(),
            name: id.into(),
            parent_id: Some(parent.into()),
        };
        let mut folders = [
            folder("a", "b"),
            folder("b", "a"),
            folder("c", "missing"),
            folder("d", "d"),
        ];
        let mut connections = [connection("x", Some("missing")), connection("y", Some("a"))];
        repair(&mut folders, &mut connections);
        let parents: Vec<_> = folders.iter().map(|f| f.parent_id.as_deref()).collect();
        assert_eq!(parents, [None, Some("a"), None, None]);
        assert_eq!(connections[0].folder_id, None);
        assert_eq!(connections[1].folder_id.as_deref(), Some("a"));
    }
}

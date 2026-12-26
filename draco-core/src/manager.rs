use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::connection::{split_session_id, DbConnection};
use crate::error::{CoreError, Result};
use crate::postgres::pool::PostgresDriver;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
    Error,
}

pub struct ManagedConnection {
    pub conn: DbConnection,
    pub status: ConnectionStatus,
    pub driver: Option<PostgresDriver>,
    pub error: Option<String>,
}

/// Tracks the lifecycle (and, once connected, the live `PostgresDriver`) of every registered
/// connection. Owned by the caller as `Arc<tokio::sync::Mutex<ConnectionManager>>` so it can be
/// shared safely by application services and tasks performing asynchronous Postgres/SSH I/O.
#[derive(Default)]
pub struct ConnectionManager {
    map: HashMap<String, ManagedConnection>,
}

impl ConnectionManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sync_connections(&mut self, connections: Vec<DbConnection>) {
        let ids: std::collections::HashSet<&str> =
            connections.iter().map(|c| c.id.as_str()).collect();
        self.map
            .retain(|id, _| ids.contains(split_session_id(id).0));

        for conn in connections {
            match self.map.get_mut(&conn.id) {
                Some(managed) => {
                    // A live session keeps the settings it was opened with, so changing them
                    // closes it and the next connect applies the new ones.
                    if !managed.conn.same_session(&conn) {
                        managed.driver = None;
                        managed.status = ConnectionStatus::Disconnected;
                        managed.error = None;
                    }
                    managed.conn = conn;
                }
                None => {
                    self.map.insert(
                        conn.id.clone(),
                        ManagedConnection {
                            conn,
                            status: ConnectionStatus::Disconnected,
                            driver: None,
                            error: None,
                        },
                    );
                }
            }
        }
        self.sync_database_sessions();
    }

    /// Database sessions follow the connection they were opened from: they close when it is not
    /// connected or no longer describes the same session, and otherwise take its new label.
    fn sync_database_sessions(&mut self) {
        let sessions: Vec<String> = self
            .map
            .keys()
            .filter(|id| split_session_id(id).1.is_some())
            .cloned()
            .collect();
        for id in sessions {
            let (connection_id, database) = split_session_id(&id);
            let current = self
                .map
                .get(connection_id)
                .filter(|parent| parent.status == ConnectionStatus::Connected)
                .map(|parent| parent.conn.for_database(database.unwrap_or_default()));
            match (current, self.map.get_mut(&id)) {
                (Some(conn), Some(managed)) if managed.conn.same_session(&conn) => {
                    managed.conn = conn;
                }
                _ => {
                    self.map.remove(&id);
                }
            }
        }
    }

    /// Registers a live session in another database of a connected connection. Returns whether it
    /// was kept: the connection may have been closed or changed while the session was opening.
    pub fn add_database_session(&mut self, conn: DbConnection, driver: PostgresDriver) -> bool {
        let id = conn.id.clone();
        self.map.insert(
            id.clone(),
            ManagedConnection {
                conn,
                status: ConnectionStatus::Connected,
                driver: Some(driver),
                error: None,
            },
        );
        self.sync_database_sessions();
        self.map.contains_key(&id)
    }

    /// The open database sessions of a saved connection, ordered by database.
    pub fn database_sessions(&self, connection_id: &str) -> Vec<DbConnection> {
        let mut sessions: Vec<DbConnection> = self
            .map
            .values()
            .filter(|managed| {
                let (parent, database) = split_session_id(&managed.conn.id);
                parent == connection_id && database.is_some()
            })
            .map(|managed| managed.conn.clone())
            .collect();
        sessions.sort_by(|left, right| left.database.cmp(&right.database));
        sessions
    }

    pub fn get(&self, id: &str) -> Option<&ManagedConnection> {
        self.map.get(id)
    }

    pub fn get_driver(&self, id: &str) -> Option<&PostgresDriver> {
        self.map.get(id).and_then(|m| m.driver.as_ref())
    }

    /// Returns a cheap clone of the driver's pool/tunnel handle so application queries can run
    /// without holding the manager mutex for their entire duration.
    pub fn get_driver_handle(&self, id: &str) -> Option<PostgresDriver> {
        self.get_driver(id).cloned()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        &mut self,
        id: &str,
        password: &str,
        statement_timeout_ms: u32,
        ssh_password: Option<&str>,
        jump_password: Option<&str>,
    ) -> Result<()> {
        let conn = {
            let managed = self.map.get_mut(id).ok_or(CoreError::NotRegistered)?;
            managed.status = ConnectionStatus::Connecting;
            managed.conn.clone()
        };

        let app_name = format!("draco-{id}");
        match PostgresDriver::connect(
            &conn,
            password,
            statement_timeout_ms,
            &app_name,
            ssh_password,
            jump_password,
        )
        .await
        {
            Ok(driver) => {
                let managed = self.map.get_mut(id).ok_or(CoreError::NotRegistered)?;
                managed.driver = Some(driver);
                managed.status = ConnectionStatus::Connected;
                managed.error = None;
                Ok(())
            }
            Err(err) => {
                if let Some(managed) = self.map.get_mut(id) {
                    managed.status = ConnectionStatus::Error;
                    managed.error = Some(err.to_string());
                }
                Err(err)
            }
        }
    }

    pub async fn disconnect(&mut self, id: &str) {
        let Some(managed) = self.map.get_mut(id) else {
            return;
        };
        let driver = managed.driver.take();
        if let Some(driver) = driver {
            driver.disconnect().await;
        }
        managed.status = ConnectionStatus::Disconnected;
        managed.error = None;
        if split_session_id(id).1.is_some() {
            self.map.remove(id);
        }
        self.sync_database_sessions();
    }

    pub fn get_statuses(&self) -> HashMap<String, ConnectionStatus> {
        self.map
            .iter()
            .map(|(id, m)| (id.clone(), m.status))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_conn(id: &str, label: &str) -> DbConnection {
        DbConnection {
            id: id.to_string(),
            label: label.to_string(),
            host: "localhost".to_string(),
            port: 5432,
            database: "db".to_string(),
            user: "u".to_string(),
            ..Default::default()
        }
    }

    /// Registers a session without a live driver, which is all the bookkeeping needs.
    fn open_session(mgr: &mut ConnectionManager, connection_id: &str, database: &str) {
        let parent = mgr.map.get_mut(connection_id).unwrap();
        parent.status = ConnectionStatus::Connected;
        let conn = parent.conn.for_database(database);
        mgr.map.insert(
            conn.id.clone(),
            ManagedConnection {
                conn,
                status: ConnectionStatus::Connected,
                driver: None,
                error: None,
            },
        );
    }

    #[test]
    fn database_sessions_inherit_the_safeguards_and_follow_their_connection() {
        let mut mgr = ConnectionManager::new();
        let mut a = make_conn("a", "A");
        a.read_only = true;
        a.environment = Some(crate::connection::ConnectionEnvironment::Production);
        mgr.sync_connections(vec![a.clone(), make_conn("b", "B")]);
        open_session(&mut mgr, "a", "sales");
        open_session(&mut mgr, "a", "odd::name");
        open_session(&mut mgr, "b", "sales");

        let sessions = mgr.database_sessions("a");
        let names: Vec<&str> = sessions.iter().map(|c| c.database.as_str()).collect();
        assert_eq!(names, ["odd::name", "sales"]);
        assert_eq!(sessions[1].id, "a::sales");
        assert_eq!(sessions[1].label, "A / sales");
        assert!(sessions.iter().all(|c| c.read_only));
        assert!(sessions.iter().all(|c| c.environment == a.environment));

        // A new label or environment reaches the open sessions.
        a.label = "Renamed".to_string();
        a.environment = None;
        mgr.sync_connections(vec![a.clone(), make_conn("b", "B")]);
        let sessions = mgr.database_sessions("a");
        assert_eq!(sessions[1].label, "Renamed / sales");
        assert_eq!(sessions[1].environment, None);

        // Anything the session depends on closes them, and only for that connection.
        a.host = "elsewhere".to_string();
        mgr.sync_connections(vec![a, make_conn("b", "B")]);
        assert!(mgr.database_sessions("a").is_empty());
        assert_eq!(mgr.database_sessions("b").len(), 1);
    }

    #[tokio::test]
    async fn closing_a_connection_closes_its_databases_but_not_the_reverse() {
        let mut mgr = ConnectionManager::new();
        mgr.sync_connections(vec![make_conn("a", "A")]);
        open_session(&mut mgr, "a", "one");
        open_session(&mut mgr, "a", "two");
        mgr.disconnect("a::one").await;
        assert!(mgr.get("a::one").is_none());
        assert_eq!(mgr.get("a").unwrap().status, ConnectionStatus::Connected);
        assert_eq!(mgr.database_sessions("a").len(), 1);
        mgr.disconnect("a").await;
        assert!(mgr.database_sessions("a").is_empty());

        open_session(&mut mgr, "a", "one");
        mgr.sync_connections(Vec::new());
        assert!(mgr.get("a::one").is_none());
    }

    #[test]
    fn get_statuses_empty_when_no_connections_registered() {
        let mgr = ConnectionManager::new();
        assert!(mgr.get_statuses().is_empty());
    }

    #[test]
    fn get_returns_none_for_unknown_id() {
        let mgr = ConnectionManager::new();
        assert!(mgr.get("unknown").is_none());
    }

    #[test]
    fn get_driver_returns_none_for_unknown_id() {
        let mgr = ConnectionManager::new();
        assert!(mgr.get_driver("unknown").is_none());
    }

    #[test]
    fn registers_new_connections_with_disconnected_status() {
        let mut mgr = ConnectionManager::new();
        mgr.sync_connections(vec![make_conn("a", "a"), make_conn("b", "b")]);
        let s = mgr.get_statuses();
        assert_eq!(s["a"], ConnectionStatus::Disconnected);
        assert_eq!(s["b"], ConnectionStatus::Disconnected);
    }

    #[test]
    fn removes_connections_no_longer_in_the_list() {
        let mut mgr = ConnectionManager::new();
        mgr.sync_connections(vec![make_conn("a", "a"), make_conn("b", "b")]);
        mgr.sync_connections(vec![make_conn("a", "a")]);
        let s = mgr.get_statuses();
        assert_eq!(s["a"], ConnectionStatus::Disconnected);
        assert!(!s.contains_key("b"));
    }

    #[test]
    fn updates_connection_metadata_for_an_existing_id() {
        let mut mgr = ConnectionManager::new();
        mgr.sync_connections(vec![make_conn("a", "Old Label")]);
        mgr.sync_connections(vec![make_conn("a", "New Label")]);
        assert_eq!(mgr.get("a").unwrap().conn.label, "New Label");
    }

    #[test]
    fn preserves_status_of_existing_connections_across_sync() {
        let mut mgr = ConnectionManager::new();
        mgr.sync_connections(vec![make_conn("a", "a")]);
        mgr.map.get_mut("a").unwrap().status = ConnectionStatus::Error;
        mgr.sync_connections(vec![make_conn("a", "a")]);
        assert_eq!(mgr.get("a").unwrap().status, ConnectionStatus::Error);
    }

    #[test]
    fn switching_read_only_closes_the_live_session() {
        let mut mgr = ConnectionManager::new();
        mgr.sync_connections(vec![make_conn("a", "a")]);
        mgr.map.get_mut("a").unwrap().status = ConnectionStatus::Connected;
        let mut read_only = make_conn("a", "a");
        read_only.read_only = true;
        mgr.sync_connections(vec![read_only.clone()]);
        assert_eq!(mgr.get("a").unwrap().status, ConnectionStatus::Disconnected);
        assert!(mgr.get("a").unwrap().conn.read_only);

        mgr.map.get_mut("a").unwrap().status = ConnectionStatus::Connected;
        mgr.sync_connections(vec![read_only]);
        assert_eq!(mgr.get("a").unwrap().status, ConnectionStatus::Connected);
    }

    #[test]
    fn empty_list_removes_all_connections() {
        let mut mgr = ConnectionManager::new();
        mgr.sync_connections(vec![make_conn("a", "a"), make_conn("b", "b")]);
        mgr.sync_connections(vec![]);
        assert!(mgr.get_statuses().is_empty());
    }

    #[test]
    fn get_returns_the_managed_connection_after_sync() {
        let mut mgr = ConnectionManager::new();
        mgr.sync_connections(vec![make_conn("x", "x")]);
        let mc = mgr.get("x").unwrap();
        assert_eq!(mc.conn.id, "x");
        assert_eq!(mc.status, ConnectionStatus::Disconnected);
    }

    #[test]
    fn get_driver_returns_none_for_disconnected_connections() {
        let mut mgr = ConnectionManager::new();
        mgr.sync_connections(vec![make_conn("a", "a")]);
        assert!(mgr.get_driver("a").is_none());
    }

    #[test]
    fn returns_correct_statuses_for_multiple_connections() {
        let mut mgr = ConnectionManager::new();
        mgr.sync_connections(vec![
            make_conn("a", "a"),
            make_conn("b", "b"),
            make_conn("c", "c"),
        ]);
        let s = mgr.get_statuses();
        assert_eq!(s.len(), 3);
        assert!(s.values().all(|v| *v == ConnectionStatus::Disconnected));
    }

    #[tokio::test]
    async fn disconnect_on_unknown_id_does_not_panic() {
        let mut mgr = ConnectionManager::new();
        mgr.disconnect("never-registered").await;
    }
}

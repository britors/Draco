use serde::{Deserialize, Serialize};

/// Where a connection points. It only drives visual cues and the production write
/// confirmation; it never grants or removes permissions by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionEnvironment {
    Development,
    Staging,
    Production,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbConnection {
    pub id: String,
    pub label: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    #[serde(default)]
    pub ssl: bool,
    /// With `ssl`, also requires a trusted server certificate issued for `host`. Off means
    /// "encrypt, accept any certificate", which is what connections saved by older versions get.
    #[serde(default)]
    pub ssl_verify: bool,
    /// PEM file with the CAs trusted by `ssl_verify`; the system's CAs when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssl_ca_path: Option<String>,
    #[serde(default)]
    pub ssh_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_key_path: Option<String>,
    /// Jump host (`ProxyJump`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_jump_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_jump_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_jump_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_jump_key_path: Option<String>,
    #[serde(default)]
    pub favorite: bool,
    /// The folder (`folders::ConnectionFolder`) it is listed in; absent at the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<ConnectionEnvironment>,
    /// Opens every session with `default_transaction_read_only = on`, so PostgreSQL itself
    /// refuses writes; Draco also refuses its own write operations on such a connection.
    #[serde(default)]
    pub read_only: bool,
}

/// A connection being edited/created, before it has an id or has passed validation.
#[derive(Debug, Clone, Default)]
pub struct DbConnectionDraft {
    pub label: String,
    pub host: String,
    pub port: u32,
    pub database: String,
    pub user: String,
    pub ssl: bool,
}

impl DbConnection {
    /// This connection pointed at another database of the same server, as its own session. It
    /// keeps the environment and read-only mode; the label names the database.
    pub fn for_database(&self, database: &str) -> Self {
        Self {
            id: database_session_id(&self.id, database),
            label: format!("{} / {database}", self.label),
            database: database.to_string(),
            ..self.clone()
        }
    }

    /// Whether a session opened with `other` is still valid for `self`: only the label, favorite,
    /// folder and environment, which do not affect the session, may differ.
    pub fn same_session(&self, other: &Self) -> bool {
        let comparable = |conn: &Self| Self {
            label: String::new(),
            favorite: false,
            folder_id: None,
            environment: None,
            ..conn.clone()
        };
        comparable(self) == comparable(other)
    }

    /// The TLS mode the connection asks for.
    pub fn tls_mode(&self) -> TlsMode {
        match (self.ssl, self.ssl_verify) {
            (false, _) => TlsMode::Disabled,
            (true, false) => TlsMode::Encrypt,
            (true, true) => TlsMode::Verify {
                ca_path: self.ssl_ca_path.clone(),
            },
        }
    }
}

/// Separates a saved connection's id from a database name in the id of a database session.
const DATABASE_SESSION_SEPARATOR: &str = "::";

/// Id of the session a saved connection opens in another database of the same server.
pub fn database_session_id(connection_id: &str, database: &str) -> String {
    format!("{connection_id}{DATABASE_SESSION_SEPARATOR}{database}")
}

/// Splits an id into the saved connection's id and, for a database session, the database.
pub fn split_session_id(id: &str) -> (&str, Option<&str>) {
    match id.split_once(DATABASE_SESSION_SEPARATOR) {
        Some((connection_id, database)) => (connection_id, Some(database)),
        None => (id, None),
    }
}

/// How a connection uses TLS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsMode {
    Disabled,
    /// Encrypt without checking who the server is.
    Encrypt,
    /// Encrypt and require a certificate issued for the host by a trusted CA.
    Verify {
        ca_path: Option<String>,
    },
}

impl Default for DbConnection {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: String::new(),
            host: "localhost".to_string(),
            port: 5432,
            database: String::new(),
            user: String::new(),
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
}

/// Validates a connection draft, returning one error message per violated rule (empty when
/// the draft is valid). `port` is `u32` so that a missing/unparsed port (represented as `0`
/// by callers) is rejected the same way an out-of-range port is.
pub fn validate_connection(draft: &DbConnectionDraft) -> Vec<String> {
    let mut errors = Vec::new();
    if draft.label.trim().is_empty() {
        errors.push("Label is required".to_string());
    }
    if draft.host.trim().is_empty() {
        errors.push("Host is required".to_string());
    }
    if draft.database.trim().is_empty() {
        errors.push("Database is required".to_string());
    }
    if draft.user.trim().is_empty() {
        errors.push("User is required".to_string());
    }
    if draft.port < 1 || draft.port > 65535 {
        errors.push("Port must be between 1 and 65535".to_string());
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_and_read_only_round_trip_through_toml() {
        let conn = DbConnection {
            id: "prod".into(),
            environment: Some(ConnectionEnvironment::Production),
            read_only: true,
            ..DbConnection::default()
        };
        let stored = toml::to_string(&conn).expect("serialize connection");
        assert!(stored.contains("environment = \"production\""));
        assert!(stored.contains("read_only = true"));
        assert_eq!(
            toml::from_str::<DbConnection>(&stored).expect("parse"),
            conn
        );

        // Files written before these fields existed keep loading as read-write with no
        // environment.
        let legacy: DbConnection = toml::from_str(
            "id = \"a\"\nlabel = \"A\"\nhost = \"h\"\nport = 5432\ndatabase = \"d\"\nuser = \"u\"\n",
        )
        .expect("parse legacy connection");
        assert_eq!(legacy.environment, None);
        assert!(!legacy.read_only);
        assert!(!toml::to_string(&legacy).unwrap().contains("environment"));
    }

    fn valid_draft() -> DbConnectionDraft {
        DbConnectionDraft {
            label: "Local".to_string(),
            host: "localhost".to_string(),
            port: 5432,
            database: "mydb".to_string(),
            user: "postgres".to_string(),
            ssl: false,
        }
    }

    #[test]
    fn no_errors_for_fully_valid_connection() {
        assert!(validate_connection(&valid_draft()).is_empty());
    }

    #[test]
    fn requires_label() {
        let mut d = valid_draft();
        d.label = String::new();
        assert!(validate_connection(&d).iter().any(|e| e.contains("Label")));
    }

    #[test]
    fn treats_whitespace_only_label_as_missing() {
        let mut d = valid_draft();
        d.label = "   ".to_string();
        assert!(validate_connection(&d).iter().any(|e| e.contains("Label")));
    }

    #[test]
    fn requires_host() {
        let mut d = valid_draft();
        d.host = String::new();
        assert!(validate_connection(&d).iter().any(|e| e.contains("Host")));
    }

    #[test]
    fn requires_database() {
        let mut d = valid_draft();
        d.database = String::new();
        assert!(validate_connection(&d)
            .iter()
            .any(|e| e.contains("Database")));
    }

    #[test]
    fn requires_user() {
        let mut d = valid_draft();
        d.user = String::new();
        assert!(validate_connection(&d).iter().any(|e| e.contains("User")));
    }

    #[test]
    fn rejects_port_0() {
        let mut d = valid_draft();
        d.port = 0;
        assert!(validate_connection(&d).iter().any(|e| e.contains("Port")));
    }

    #[test]
    fn rejects_port_over_65535() {
        let mut d = valid_draft();
        d.port = 65536;
        assert!(validate_connection(&d).iter().any(|e| e.contains("Port")));
    }

    #[test]
    fn accepts_port_boundary_1() {
        let mut d = valid_draft();
        d.port = 1;
        assert!(!validate_connection(&d).iter().any(|e| e.contains("Port")));
    }

    #[test]
    fn accepts_port_boundary_65535() {
        let mut d = valid_draft();
        d.port = 65535;
        assert!(!validate_connection(&d).iter().any(|e| e.contains("Port")));
    }

    #[test]
    fn accumulates_multiple_errors() {
        let d = DbConnectionDraft::default();
        assert!(validate_connection(&d).len() >= 4);
    }

    #[test]
    fn default_connection_has_port_5432() {
        assert_eq!(DbConnection::default().port, 5432);
    }

    #[test]
    fn default_connection_has_localhost_host() {
        assert_eq!(DbConnection::default().host, "localhost");
    }

    #[test]
    fn default_connection_has_ssl_false() {
        assert!(!DbConnection::default().ssl);
    }

    #[test]
    fn default_connection_has_empty_label_database_user() {
        let d = DbConnection::default();
        assert_eq!(d.label, "");
        assert_eq!(d.database, "");
        assert_eq!(d.user, "");
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("not connected")]
    NotConnected,
    #[error("connection not registered")]
    NotRegistered,
    #[error(transparent)]
    Postgres(#[from] tokio_postgres::Error),
    #[error(transparent)]
    Pool(#[from] deadpool_postgres::PoolError),
    #[error(transparent)]
    BuildPool(#[from] deadpool_postgres::BuildError),
    #[error(transparent)]
    Tls(#[from] rustls::Error),
    #[error(transparent)]
    Ssh(#[from] russh::Error),
    #[error(transparent)]
    SshKeys(#[from] russh::keys::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    TomlDe(#[from] toml::de::Error),
    #[error(transparent)]
    TomlSer(#[from] toml::ser::Error),
    #[error(transparent)]
    Secret(#[from] keyring::Error),
    #[error("secret store task failed: {0}")]
    SecretTask(#[from] tokio::task::JoinError),
    /// A local file exists but cannot be parsed. It is left untouched (a copy is kept beside it)
    /// so that saving never replaces data the user could still recover.
    #[error("the local file {0} is damaged and was left unchanged")]
    DamagedFile(&'static str),
    /// The CA file (or the system's CA store) has no usable certificate. No path is included.
    #[error("no usable CA certificate was found")]
    CaCertificates,
    /// The SSH server refused the user, password or key.
    #[error("SSH authentication failed for {0}")]
    SshAuthentication(String),
    #[error("{0}")]
    Other(String),
}

impl From<String> for CoreError {
    fn from(s: String) -> Self {
        CoreError::Other(s)
    }
}

/// Why a connection could not be opened, in terms the user can act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionFailure {
    /// PostgreSQL answered and refused the session; holds its own message.
    Server(String),
    /// Nothing listens on that host and port.
    Refused,
    HostNotFound,
    TimedOut,
    Unreachable,
    /// The connection asks for TLS and the server does not offer it.
    TlsUnsupported,
    /// The server closed the connection before answering.
    Closed,
    SshAuthentication,
    /// The host key is not the one recorded in `known_hosts`.
    SshHostKey,
    SshKeyFile,
    Ssh,
    SecretStore,
}

impl CoreError {
    /// The reason behind a failed connection attempt, or `None` when it is not a known one.
    pub fn connection_failure(&self) -> Option<ConnectionFailure> {
        use std::io::ErrorKind;
        match self {
            CoreError::SshAuthentication(_) => return Some(ConnectionFailure::SshAuthentication),
            CoreError::Ssh(russh::Error::UnknownKey) => return Some(ConnectionFailure::SshHostKey),
            CoreError::SshKeys(_) => return Some(ConnectionFailure::SshKeyFile),
            CoreError::Secret(_) | CoreError::SecretTask(_) => {
                return Some(ConnectionFailure::SecretStore)
            }
            CoreError::Pool(deadpool_postgres::PoolError::Timeout(
                deadpool_postgres::TimeoutType::Create,
            )) => return Some(ConnectionFailure::TimedOut),
            _ => {}
        }
        // `transparent` variants hide themselves from the chain, so it starts at the inner error.
        let mut current: Option<&(dyn std::error::Error + 'static)> = match self {
            CoreError::Postgres(error) => Some(error),
            CoreError::Pool(deadpool_postgres::PoolError::Backend(error)) => Some(error),
            CoreError::Io(error) => Some(error),
            CoreError::Ssh(russh::Error::IO(error)) => Some(error),
            _ => None,
        };
        let mut closed = false;
        while let Some(error) = current {
            if let Some(error) = error.downcast_ref::<tokio_postgres::Error>() {
                if let Some(reported) = error.as_db_error() {
                    return Some(ConnectionFailure::Server(reported.message().to_string()));
                }
                closed |= error.is_closed();
            }
            if let Some(error) = error.downcast_ref::<std::io::Error>() {
                match error.kind() {
                    ErrorKind::ConnectionRefused => return Some(ConnectionFailure::Refused),
                    ErrorKind::TimedOut => return Some(ConnectionFailure::TimedOut),
                    ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => {
                        return Some(ConnectionFailure::Unreachable)
                    }
                    ErrorKind::UnexpectedEof
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::BrokenPipe => closed = true,
                    _ => {}
                }
            }
            // Neither the standard library nor tokio-postgres has a type for these two.
            let text = error.to_string();
            if text.contains("failed to lookup address") || text.contains("No such host is known") {
                return Some(ConnectionFailure::HostNotFound);
            }
            if text.contains("server does not support TLS") {
                return Some(ConnectionFailure::TlsUnsupported);
            }
            current = error.source();
        }
        if closed {
            Some(ConnectionFailure::Closed)
        } else if matches!(self, CoreError::Ssh(_)) {
            Some(ConnectionFailure::Ssh)
        } else {
            None
        }
    }

    /// The server's TLS certificate was refused: unknown issuer, wrong host, expired and so on.
    pub fn is_certificate_rejected(&self) -> bool {
        // `Tls` is transparent, so its own error does not show up in the source chain.
        if matches!(self, CoreError::Tls(rustls::Error::InvalidCertificate(_))) {
            return true;
        }
        let mut source = std::error::Error::source(self);
        while let Some(err) = source {
            // An `io::Error` skips the error it wraps in `source()`.
            let wrapped = err
                .downcast_ref::<std::io::Error>()
                .and_then(|io| io.get_ref())
                .and_then(|inner| inner.downcast_ref::<rustls::Error>());
            if let Some(rustls::Error::InvalidCertificate(_)) =
                wrapped.or_else(|| err.downcast_ref::<rustls::Error>())
            {
                return true;
            }
            source = err.source();
        }
        false
    }

    /// Every pooled connection stayed busy for the whole wait.
    pub fn is_pool_busy(&self) -> bool {
        matches!(
            self,
            CoreError::Pool(deadpool_postgres::PoolError::Timeout(
                deadpool_postgres::TimeoutType::Wait
            ))
        )
    }

    /// Full user-facing message, walking the whole `source()` chain — plain `{err}`/`to_string()`
    /// on a `CoreError::Postgres` only prints `tokio_postgres::Error`'s generic per-`Kind` label
    /// (literally the string `"db error"` for `Kind::Db`, `"error communicating with the
    /// server"` for `Kind::Io`, etc.); the actual Postgres-reported reason (severity, message,
    /// `DETAIL`, `HINT`) only lives on the wrapped `DbError`/`io::Error` in `source()`. UI code
    /// that shows an error to the user should call this instead of `{err}`.
    pub fn detailed_message(&self) -> String {
        let mut message = self.to_string();
        let mut source = std::error::Error::source(self);
        while let Some(err) = source {
            message.push_str(": ");
            message.push_str(&err.to_string());
            source = err.source();
        }
        message
    }
}

pub type Result<T> = std::result::Result<T, CoreError>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{connection::DbConnection, postgres::PostgresDriver};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn failure(
        host: &str,
        port: u16,
        ca: Option<&std::path::Path>,
    ) -> Option<ConnectionFailure> {
        let conn = DbConnection {
            id: "x".into(),
            host: host.into(),
            port,
            database: "app".into(),
            user: "someone".into(),
            ssl: ca.is_some(),
            ssl_verify: ca.is_some(),
            ssl_ca_path: ca.map(|path| path.display().to_string()),
            ..Default::default()
        };
        PostgresDriver::connect(&conn, "password", 1_000, "draco-test", None, None)
            .await
            .err()
            .expect("the connection fails")
            .connection_failure()
    }

    /// Reads the client's first message, sends `reply` and hangs up.
    async fn server(reply: &'static [u8]) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0_u8; 1024];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(reply).await;
            }
        });
        port
    }

    #[tokio::test]
    async fn a_failed_connection_has_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        let key = rcgen::KeyPair::generate().unwrap();
        let certificate = rcgen::CertificateParams::new(Vec::new()).unwrap();
        std::fs::write(&ca, certificate.self_signed(&key).unwrap().pem()).unwrap();
        let unused = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let unused_port = unused.local_addr().unwrap().port();
        drop(unused);
        assert_eq!(
            failure("127.0.0.1", unused_port, None).await,
            Some(ConnectionFailure::Refused)
        );
        assert_eq!(
            failure("draco-missing.invalid", 5432, None).await,
            Some(ConnectionFailure::HostNotFound)
        );
        assert_eq!(
            failure("127.0.0.1", server(b"").await, None).await,
            Some(ConnectionFailure::Closed)
        );
        // A verified connection never goes on in plain text because the server says it has no TLS.
        assert_eq!(
            failure("127.0.0.1", server(b"N").await, Some(&ca)).await,
            Some(ConnectionFailure::TlsUnsupported)
        );
        let refusal = b"E\0\0\0\x23SFATAL\0C28P01\0Mwrong password\0\0";
        assert_eq!(
            failure("127.0.0.1", server(refusal).await, None).await,
            Some(ConnectionFailure::Server("wrong password".into()))
        );
    }
}

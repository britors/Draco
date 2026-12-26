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
    #[error("{0}")]
    Other(String),
}

impl From<String> for CoreError {
    fn from(s: String) -> Self {
        CoreError::Other(s)
    }
}

impl CoreError {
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

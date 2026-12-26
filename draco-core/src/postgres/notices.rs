//! Messages the server sends beside a statement's result (`RAISE NOTICE`, "table does not exist,
//! skipping" and so on). tokio-postgres hands them to whoever drives the connection, so the pool
//! drives its own connections here and keeps the messages of each session apart.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use deadpool_postgres::Connect;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio_postgres::error::DbError;
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::{AsyncMessage, Client, Config, Error, SimpleQueryMessage, Socket};

/// Most messages kept for one operation; a loop with `RAISE NOTICE` can send millions.
pub const MAX_NOTICES: usize = 500;

/// Most characters kept of each text of a message.
const MAX_NOTICE_CHARS: usize = 4_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerNotice {
    /// `NOTICE`, `WARNING`, `INFO`…, in the server's language.
    pub severity: String,
    pub message: String,
    pub detail: Option<String>,
    pub hint: Option<String>,
}

impl From<&DbError> for ServerNotice {
    fn from(notice: &DbError) -> Self {
        let cut = |text: &str| text.chars().take(MAX_NOTICE_CHARS).collect::<String>();
        Self {
            severity: cut(notice.severity()),
            message: cut(notice.message()),
            detail: notice.detail().map(cut),
            hint: notice.hint().map(cut),
        }
    }
}

type Buffer = Arc<Mutex<Vec<ServerNotice>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The messages of every session of a pool, by backend process ID.
#[derive(Debug, Clone, Default)]
pub(crate) struct Notices(Arc<Mutex<HashMap<String, Buffer>>>);

/// The messages of one session since `Notices::listen`.
pub(crate) struct Listening(Option<Buffer>);

impl Notices {
    /// Forgets what the session said so far and returns a handle on what it says next. Behind a
    /// pooler that swaps backends the session may be unknown; it then has no messages.
    pub(crate) async fn listen(&self, client: &Client) -> Listening {
        let buffer = match backend_pid(client).await {
            Some(pid) => lock(&self.0).get(&pid).cloned(),
            None => None,
        };
        if let Some(buffer) = &buffer {
            lock(buffer).clear();
        }
        Listening(buffer)
    }
}

impl Listening {
    pub(crate) fn take(self) -> Vec<ServerNotice> {
        self.0
            .map(|buffer| std::mem::take(&mut *lock(&buffer)))
            .unwrap_or_default()
    }
}

async fn backend_pid(client: &Client) -> Option<String> {
    let messages = client
        .simple_query("SELECT pg_catalog.pg_backend_pid()")
        .await
        .ok()?;
    messages.iter().find_map(|message| match message {
        SimpleQueryMessage::Row(row) => row.get(0).map(str::to_string),
        _ => None,
    })
}

/// Opens the pool's connections and records their messages.
pub(crate) struct NoticeConnect<T> {
    pub tls: T,
    pub notices: Notices,
}

type Connecting<'a> =
    Pin<Box<dyn Future<Output = Result<(Client, JoinHandle<()>), Error>> + Send + 'a>>;

impl<T> Connect for NoticeConnect<T>
where
    T: MakeTlsConnect<Socket> + Clone + Sync + Send + 'static,
    T::Stream: Sync + Send,
    T::TlsConnect: Sync + Send,
    <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
    fn connect(&self, config: &Config) -> Connecting<'_> {
        let tls = self.tls.clone();
        let config = config.clone();
        let sessions = self.notices.clone();
        Box::pin(async move {
            let (client, mut connection) = config.connect(tls).await?;
            let buffer = Buffer::default();
            let received = buffer.clone();
            let task = tokio::spawn(async move {
                loop {
                    match std::future::poll_fn(|cx| connection.poll_message(cx)).await {
                        Some(Ok(AsyncMessage::Notice(notice))) => {
                            let mut received = lock(&received);
                            if received.len() < MAX_NOTICES {
                                received.push(ServerNotice::from(&notice));
                            }
                        }
                        Some(Ok(_)) => {}
                        Some(Err(error)) => {
                            tracing::warn!("PostgreSQL connection error: {error}");
                            break;
                        }
                        None => break,
                    }
                }
            });
            if let Some(pid) = backend_pid(&client).await {
                let mut sessions = lock(&sessions.0);
                // Closed sessions leave only the map's own reference behind.
                sessions.retain(|_, buffer| Arc::strong_count(buffer) > 1);
                sessions.insert(pid, buffer);
            }
            Ok((client, task))
        })
    }
}

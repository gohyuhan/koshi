//! The router side of a forward connection: the away registry and the end
//! a stream connects to.
//!
//! A forward connection that drops goes away: this registry holds its
//! stream engine, keyed by the hash of its resume token, under its grant.
//! A return takes the away connection back. An away connection ends at
//! the away limit, when a ninth away connection of its grant arrives, or
//! when its grant ends.
//!
//! The connect helper names one end per operating system and validates the
//! wire name list before it connects.

use std::io;
use std::net::ToSocketAddrs;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::{Duration, Instant};

use koshi_ipc::forward_stream::{
    classify_connect_error, ForwardConnectEnd, ForwardStreamEngine, StreamRefusal, StreamSocket,
};
use koshi_ipc::remote_tokens::is_token_hash_matching;
use koshi_ipc::transport::{connect_tcp_stream, CONNECT_WAIT_DURATION};

/// How many away forward connections one grant holds at once: 8. A ninth
/// going away ends the one away longest.
pub(crate) const MAX_AWAY_FORWARD_CONNECTION_COUNT_PER_GRANT: usize = 8;

/// How long a forward connection may stay away before it ends: 24 hours.
pub(crate) const FORWARD_AWAY_LIMIT_DURATION: Duration = Duration::from_secs(24 * 60 * 60);

/// One forward connection that is away: its engine, its grant, and the
/// current and previous resume token hashes.
pub(crate) struct AwayForwardConnection {
    /// The hash of the grant the connection was admitted under.
    pub(crate) grant_token_hash: String,
    /// The hash of the resume token the last admitted answer carried.
    pub(crate) current_resume_token_hash: String,
    /// The hash carried before that one, when it stands.
    pub(crate) previous_resume_token_hash: Option<String>,
    /// The stream engine with its sockets and kept bytes.
    pub(crate) engine: ForwardStreamEngine,
    /// When the connection went away.
    pub(crate) went_away_at: Instant,
}

/// The away forward connections of this router, per grant.
pub(crate) struct ForwardConnectionRegistry {
    away_connections: Vec<AwayForwardConnection>,
    away_limit_duration: Duration,
}

impl Default for ForwardConnectionRegistry {
    fn default() -> ForwardConnectionRegistry {
        ForwardConnectionRegistry::new()
    }
}

impl ForwardConnectionRegistry {
    /// An empty registry with the production away limit.
    #[must_use]
    pub(crate) fn new() -> ForwardConnectionRegistry {
        ForwardConnectionRegistry {
            away_connections: Vec::new(),
            away_limit_duration: FORWARD_AWAY_LIMIT_DURATION,
        }
    }

    /// An empty registry with the given away limit. Tests pass a short one.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_with_away_limit_duration(
        away_limit_duration: Duration,
    ) -> ForwardConnectionRegistry {
        ForwardConnectionRegistry {
            away_connections: Vec::new(),
            away_limit_duration,
        }
    }

    /// Take back the away connection of `grant_token_hash` whose current or
    /// previous resume token hash matches `presented_resume_token_hash`.
    /// Every away connection of the grant is compared through its last byte, whatever
    /// matched before it.
    pub(crate) fn take_away_for_return(
        &mut self,
        grant_token_hash: &str,
        presented_resume_token_hash: &str,
    ) -> Option<AwayForwardConnection> {
        let mut matched_index: Option<usize> = None;
        for (away_connection_index, away_connection) in self.away_connections.iter().enumerate() {
            if away_connection.grant_token_hash != grant_token_hash {
                continue;
            }
            let is_current_matching = is_token_hash_matching(
                &away_connection.current_resume_token_hash,
                presented_resume_token_hash,
            );
            let is_previous_matching: bool = away_connection
                .previous_resume_token_hash
                .as_deref()
                .is_some_and(|previous_resume_token_hash| {
                    is_token_hash_matching(previous_resume_token_hash, presented_resume_token_hash)
                });
            if is_current_matching || is_previous_matching {
                matched_index = Some(away_connection_index);
            }
        }
        matched_index.map(|matched_index| self.away_connections.remove(matched_index))
    }

    /// Hold one more away connection. At the per-grant cap, the away connection away
    /// longest ends first: its engine closes.
    pub(crate) fn insert_away_connection(&mut self, away_connection: AwayForwardConnection) {
        let grant_token_hash = away_connection.grant_token_hash.clone();
        let mut grant_away_connection_count = self
            .away_connections
            .iter()
            .filter(|away_connection| away_connection.grant_token_hash == grant_token_hash)
            .count();
        while grant_away_connection_count >= MAX_AWAY_FORWARD_CONNECTION_COUNT_PER_GRANT {
            let mut oldest_index: Option<usize> = None;
            let indexed_away_connections = self.away_connections.iter().enumerate();
            for (away_connection_index, away_connection) in indexed_away_connections {
                if away_connection.grant_token_hash != grant_token_hash {
                    continue;
                }
                let is_oldest = oldest_index.is_none_or(|oldest_index| {
                    away_connection.went_away_at < self.away_connections[oldest_index].went_away_at
                });
                if is_oldest {
                    oldest_index = Some(away_connection_index);
                }
            }
            let Some(oldest_index) = oldest_index else {
                break;
            };
            let ended_away_connection = self.away_connections.remove(oldest_index);
            ended_away_connection.engine.close_all();
            grant_away_connection_count -= 1;
        }
        self.away_connections.push(away_connection);
    }

    /// End every away connection at or past the away limit at `now`.
    pub(crate) fn expire_away_connections(&mut self, now: Instant) {
        let away_limit_duration = self.away_limit_duration;
        self.away_connections.retain(|away_connection| {
            if now.saturating_duration_since(away_connection.went_away_at) >= away_limit_duration {
                away_connection.engine.close_all();
                false
            } else {
                true
            }
        });
    }

    /// End every away connection of the grants whose token hashes are in
    /// `token_hashes`.
    pub(crate) fn end_away_connections_for_token_hashes(&mut self, token_hashes: &[String]) {
        self.away_connections.retain(|away_connection| {
            if token_hashes.contains(&away_connection.grant_token_hash) {
                away_connection.engine.close_all();
                false
            } else {
                true
            }
        });
    }

    /// The earliest instant at which an away connection comes due, or `None`
    /// when no connection is away.
    #[must_use]
    pub(crate) fn next_away_deadline(&self) -> Option<Instant> {
        self.away_connections
            .iter()
            .map(|entry| entry.went_away_at + self.away_limit_duration)
            .min()
    }

    /// Whether an away connection holds `engine`.
    #[must_use]
    pub(crate) fn away_engine_in_use(&self, engine: &ForwardStreamEngine) -> bool {
        self.away_connections
            .iter()
            .any(|entry| entry.engine.is_same_engine_as(engine))
    }
}

/// Connect one stream's end on this machine.
///
/// A TCP name that resolves to no address reads as
/// [`StreamRefusal::HostNotFound`]. The connect limit,
/// [`CONNECT_WAIT_DURATION`], bounds each connect attempt after resolution.
///
/// Example — a Unix socket end with names `["run", "app.sock"]` connects to
/// `/run/app.sock`.
pub(crate) fn connect_forward_end(
    connect_end: &ForwardConnectEnd,
) -> Result<StreamSocket, StreamRefusal> {
    match connect_end {
        ForwardConnectEnd::Tcp { host, port } => connect_tcp_end(host, *port),
        ForwardConnectEnd::UnixSocket { socket_path_names } => {
            connect_unix_socket_end(socket_path_names)
        }
        ForwardConnectEnd::NamedPipe { pipe_name } => connect_named_pipe_end(pipe_name),
    }
}

fn connect_tcp_end(host: &str, port: u16) -> Result<StreamSocket, StreamRefusal> {
    if host.is_empty() || host.contains('\0') {
        return Err(StreamRefusal::InvalidEndName);
    }
    let mut socket_addresses = match (host, port).to_socket_addrs() {
        Ok(socket_addresses) => socket_addresses,
        Err(_) => return Err(StreamRefusal::HostNotFound),
    };
    let Some(first_socket_address) = socket_addresses.next() else {
        return Err(StreamRefusal::HostNotFound);
    };
    let mut last_connect_error: Option<io::Error> = None;
    for socket_address in std::iter::once(first_socket_address).chain(socket_addresses) {
        match connect_tcp_stream(&socket_address, CONNECT_WAIT_DURATION) {
            Ok(stream) => return Ok(StreamSocket::from_tcp_stream(stream)),
            Err(connect_error) => last_connect_error = Some(connect_error),
        }
    }
    Err(match last_connect_error {
        Some(connect_error) => classify_connect_error(&connect_error),
        None => StreamRefusal::ConnectFailed,
    })
}

#[cfg(unix)]
fn connect_unix_socket_end(socket_path_names: &[String]) -> Result<StreamSocket, StreamRefusal> {
    let socket_path = validate_unix_socket_path(socket_path_names)?;
    std::os::unix::net::UnixStream::connect(&socket_path)
        .map(StreamSocket::from_unix_stream)
        .map_err(|connect_error| classify_connect_error(&connect_error))
}

#[cfg(not(unix))]
fn connect_unix_socket_end(_socket_path_names: &[String]) -> Result<StreamSocket, StreamRefusal> {
    Err(StreamRefusal::EndKindNotSupported)
}

/// The socket path a name list names: the root joined with each name.
///
/// # Errors
/// [`StreamRefusal::InvalidEndName`] for an empty list, or a name that is
/// empty, `.`, `..`, or holds `/` or a NUL character.
///
/// Example — `["run", "app.sock"]` gives `/run/app.sock`.
#[cfg(unix)]
fn validate_unix_socket_path(socket_path_names: &[String]) -> Result<PathBuf, StreamRefusal> {
    if socket_path_names.is_empty() {
        return Err(StreamRefusal::InvalidEndName);
    }
    let mut socket_path = PathBuf::from("/");
    for socket_path_name in socket_path_names {
        if socket_path_name.is_empty()
            || socket_path_name == "."
            || socket_path_name == ".."
            || socket_path_name.contains('/')
            || socket_path_name.contains('\0')
        {
            return Err(StreamRefusal::InvalidEndName);
        }
        socket_path.push(socket_path_name);
    }
    Ok(socket_path)
}

#[cfg(windows)]
fn connect_named_pipe_end(pipe_name: &str) -> Result<StreamSocket, StreamRefusal> {
    if pipe_name.is_empty() || pipe_name.contains('\\') || pipe_name.contains('\0') {
        return Err(StreamRefusal::InvalidEndName);
    }
    koshi_ipc::transport::connect_forward_pipe_stream(pipe_name, CONNECT_WAIT_DURATION)
        .map_err(|connect_error| classify_connect_error(&connect_error))
}

#[cfg(not(windows))]
fn connect_named_pipe_end(_pipe_name: &str) -> Result<StreamSocket, StreamRefusal> {
    Err(StreamRefusal::EndKindNotSupported)
}

#[cfg(test)]
mod tests;

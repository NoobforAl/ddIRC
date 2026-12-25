//! A small IRC server that runs inside ddIRC.
//!
//! # What it is for
//!
//! Somewhere to talk that does not need a daemon installed, an account made, or
//! a network's permission: a scratch network for trying things out, a place to
//! develop against without `dev/`'s Docker, and a target that is there when
//! nothing else is.
//!
//! # Loopback only, and that is a decision rather than a first step
//!
//! It binds `127.0.0.1` and `::1`, and nothing else. The open question in the
//! roadmap was whether it should listen further than that, and the answer is
//! no, for a reason that outlives the first version:
//!
//! Reaching this server from *another machine* means that machine's client has
//! to be given a trust anchor, because the certificate here is issued locally
//! and no public authority will ever vouch for it. Handing someone a
//! certificate to install is precisely the control this codebase has refused to
//! build — `extra_root_cert` is deliberately absent from the FFI type so that
//! nothing a user can be talked into typing becomes a trusted root. A local
//! server is not a good enough reason to open that door, and opening it for
//! this would open it for everything.
//!
//! The other half of the answer is duller and just as real: a server anyone
//! else can reach needs a routable address, a way through NAT, and a port
//! nobody else has taken. An app cannot arrange those, and pretending otherwise
//! produces a feature that works on the developer's machine.
//!
//! There is a real answer for *reachable from elsewhere*, and it is not a
//! bigger listener: publish it as an onion service, where the address is the
//! key, NAT stops mattering, and Tor authenticates which service answered. That
//! depends on shipping Tor, which is its own roadmap item — so the order the
//! two want doing in is Tor first, this second.
//!
//! # TLS, because the client will not accept anything else
//!
//! `ddirc-core` sets `use_tls` unconditionally and has no bypass, so a
//! plaintext local server would be unreachable from the app it lives in. It
//! therefore speaks real TLS with a certificate the client really verifies.
//! [`identity`] holds the whole argument for why generating one is safe here
//! when trusting a supplied one would not be.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::{broadcast, oneshot};
use tokio::task::{JoinHandle, JoinSet};

pub mod admin;
pub mod identity;
mod session;
pub mod state;

pub use admin::{
    AdminCommand, ChannelInfo, EventKind, MemberInfo, ServerEvent, ServerHandle, Snapshot, UserInfo,
};

use admin::Request;
use session::{Event, Keepalive};
use state::{ClientId, Network, DEFAULT_NETWORK_NAME, DEFAULT_SERVER_NAME};

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("the local server could not listen on port {port}: {source}")]
    Listen {
        port: u16,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Identity(#[from] identity::IdentityError),
    #[error("the local server's certificate was refused by TLS: {0}")]
    Tls(#[from] rustls::Error),
}

/// How to start the server.
#[derive(Debug, Clone)]
pub struct Config {
    /// `0` asks the operating system for a free one, which is the sensible
    /// default: nothing else needs to know the number in advance, and a fixed
    /// port is a port something else can already be holding.
    pub port: u16,
    /// What the server calls itself in its own messages.
    pub server_name: String,
    /// What it calls the network, which is what the client's rail labels it.
    pub network_name: String,
    /// Where the CA lives. The app's own private data directory.
    pub data_dir: PathBuf,
    /// How long a registered connection may say nothing before it is sent a
    /// `PING`. See [`session::Keepalive`] for why this exists at all.
    pub ping_after: Duration,
    /// How long after that `PING` before the connection is dropped.
    pub ping_timeout: Duration,
}

impl Config {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            port: 0,
            server_name: DEFAULT_SERVER_NAME.to_owned(),
            network_name: DEFAULT_NETWORK_NAME.to_owned(),
            data_dir: data_dir.into(),
            ping_after: Keepalive::default().after,
            ping_timeout: Keepalive::default().timeout,
        }
    }
}

/// A running server. Dropping it stops it.
pub struct LocalServer {
    port: u16,
    anchor_path: PathBuf,
    handle: ServerHandle,
    shutdown: Option<oneshot::Sender<()>>,
    tasks: Vec<JoinHandle<()>>,
}

impl LocalServer {
    /// Bind, and start accepting.
    ///
    /// Returns once the listener is up, so a caller that connects immediately
    /// afterwards will not race the bind. Everything after that happens on its
    /// own tasks.
    pub async fn start(config: Config) -> Result<Self, ServerError> {
        let identity = identity::load_or_create(&config.data_dir)?;
        let anchor_path = identity.anchor_path.clone();
        let acceptor = session::acceptor(identity.chain, identity.key)?;

        let v4 = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, config.port)))
            .await
            .map_err(|source| ServerError::Listen {
                port: config.port,
                source,
            })?;
        let port = v4.local_addr().map_or(config.port, |a| a.port());

        // The same port on IPv6, so that `localhost` works whichever way it
        // resolves. Not fatal if it fails: a machine with IPv6 turned off is
        // an ordinary machine, and `127.0.0.1` still reaches the server.
        let v6 = match TcpListener::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, port))).await {
            Ok(listener) => Some(listener),
            Err(e) => {
                tracing::debug!("local server: no IPv6 loopback listener ({e})");
                None
            }
        };

        let keepalive = Keepalive {
            after: config.ping_after,
            timeout: config.ping_timeout,
        };
        let (events_tx, mut events_rx) = unbounded_channel::<Event>();
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let (admin_tx, mut admin_rx) = unbounded_channel::<Request>();
        let (observer, _) = broadcast::channel(admin::EVENT_BACKLOG);
        let handle = ServerHandle::new(admin_tx, observer.clone());

        let mut network = Network::new(config.server_name, config.network_name);
        network.observe(observer);
        let state = tokio::spawn(async move {
            loop {
                tokio::select! {
                    event = events_rx.recv() => {
                        // The end of the client traffic is the end of the
                        // server. Operator requests alone do not keep it up:
                        // a handle someone forgot to drop must not be able to
                        // stop `LocalServer::stop` from returning.
                        let Some(event) = event else { break };
                        match event {
                            Event::Connected { id, tx } => network.connect(id, tx),
                            Event::Line { id, message } => network.handle(id, *message),
                            Event::Disconnected { id, reason } => network.disconnect(id, &reason),
                            Event::Quiet { id } => network.ping(id),
                        }
                    }
                    Some(request) = admin_rx.recv() => match request {
                        Request::Command { command, reply } => {
                            let outcome = network.run_admin(command);
                            if let Some(reply) = reply {
                                let _ = reply.send(outcome);
                            }
                        }
                        Request::Snapshot(reply) => {
                            let _ = reply.send(network.snapshot());
                        }
                    },
                }
            }
        });

        let accept = tokio::spawn(async move {
            let mut next: ClientId = 1;
            // Owned here, so that they end when this does. Left to themselves
            // they outlived a server that had been switched off, and `stop`
            // waited for every client to leave of its own accord.
            let mut sessions = JoinSet::new();
            loop {
                let accepted = tokio::select! {
                    // Biased so shutdown wins a tie. Otherwise a server being
                    // stopped under load can keep accepting indefinitely.
                    biased;
                    _ = &mut shutdown_rx => break,
                    result = v4.accept() => result,
                    result = accept_from(v6.as_ref()) => result,
                    // Collected as they finish, or the set would only grow.
                    Some(_) = sessions.join_next() => continue,
                };

                match accepted {
                    Ok((socket, _)) => {
                        let id = next;
                        next += 1;
                        sessions.spawn(session::serve(
                            id,
                            socket,
                            acceptor.clone(),
                            events_tx.clone(),
                            keepalive,
                        ));
                    }
                    // One connection failing to arrive says nothing about the
                    // next one; the listener is still bound and still ours.
                    Err(e) => tracing::debug!("local server: accept failed: {e}"),
                }
            }
        });

        tracing::info!("local server listening on 127.0.0.1:{port}");
        Ok(Self {
            port,
            anchor_path,
            handle,
            shutdown: Some(shutdown_tx),
            tasks: vec![accept, state],
        })
    }

    /// The port it actually bound, which is what the app has to connect to.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The certificate the client must trust to reach it.
    ///
    /// This is what the app puts in `extra_root_cert` for this one connection,
    /// and it is a certificate the app issued to itself — see [`identity`].
    pub fn anchor_path(&self) -> &Path {
        &self.anchor_path
    }

    /// A way to watch and steer the server: see [`admin`].
    pub fn handle(&self) -> ServerHandle {
        self.handle.clone()
    }

    /// Stop accepting, disconnect everybody, and wait until that is done.
    pub async fn stop(mut self) {
        self.signal();
        for task in std::mem::take(&mut self.tasks) {
            let _ = task.await;
        }
    }

    fn signal(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for LocalServer {
    /// Stops the listener even when nobody called [`LocalServer::stop`].
    ///
    /// A server that outlived its handle would keep a port bound with no way
    /// left to reach it, which is the sort of thing that only shows up as the
    /// next start failing.
    fn drop(&mut self) {
        self.signal();
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// `accept` on a listener that may not exist.
///
/// A never-resolving future stands in for the missing IPv6 listener so the
/// `select!` above can be written once rather than twice.
async fn accept_from(
    listener: Option<&TcpListener>,
) -> std::io::Result<(tokio::net::TcpStream, SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

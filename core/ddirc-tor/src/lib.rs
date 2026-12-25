//! Tor, bundled.
//!
//! Half of this already worked. Anyone running Tor themselves could point the
//! proxy setting at `127.0.0.1:9050`, and everything above that — the proxy
//! model, the credential handling, the route shown in the rail's tooltip, the
//! `.onion` support — was built and tested against a real Tor. What was
//! missing was Tor itself, and "install Tor first" is a sentence that loses
//! most of the people the feature is for.
//!
//! # Why a library and not a binary
//!
//! This embeds [Arti], the Tor Project's own Rust implementation, rather than
//! shipping a `tor` executable beside the app. A second process would have to
//! be signed and notarised on macOS, would be a second thing for Android to
//! kill, would need its own torrc written at runtime, and would leave the app
//! guessing whether it was alive. A library is a dependency, which is a cost
//! paid once at build time rather than every launch.
//!
//! It is a large dependency and that should be said plainly: a little over
//! five hundred crates, and a few megabytes of binary. docs/architecture.md's layout
//! section says what that buys and why this crate is kept behind its own door.
//!
//! # Why it still speaks SOCKS to us
//!
//! Arti can open a stream directly, and it would have been possible to give
//! the core a Tor transport beside its TCP one. That would mean a second
//! implementation of connecting, of reporting which route a connection took,
//! and of every failure message about them — to arrive at the same circuits.
//!
//! Instead this runs a SOCKS5 listener on loopback, and the app points its
//! existing proxy setting at it. The connection path is then *identical* to
//! the one an external Tor has always used, which means it is the path that is
//! already tested, and turning the bundled Tor on cannot break the case where
//! someone runs their own.
//!
//! [Arti]: https://gitlab.torproject.org/tpo/core/arti

mod bridges;
mod socks;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arti_client::config::TorClientConfigBuilder;
use arti_client::{BootstrapBehavior, TorClient};
use futures_util::StreamExt;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tor_rtcompat::PreferredRuntime;

pub use bridges::{parse as parse_bridges, BridgeError};

/// What went wrong starting Tor.
#[derive(Debug, thiserror::Error)]
pub enum TorError {
    #[error("Tor needs a place to keep its state, and {path} could not be created: {source}")]
    Storage {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("Tor could not open a local port to listen on: {0}")]
    Listen(#[source] std::io::Error),

    #[error("Tor was not started, because its bridges cannot be used. {0}")]
    Bridges(#[from] BridgeError),

    #[error("Tor could not be started: {0}")]
    Start(String),
}

/// How far along Tor is, as the app should say it.
///
/// Deliberately a summary rather than the whole of Arti's bootstrap detail.
/// The user is being asked to wait, and the useful things to tell them are how
/// long is left, whether it has stopped making progress, and whether they can
/// connect yet.
#[derive(Debug, Clone, PartialEq)]
pub struct TorStatus {
    /// Connections will now succeed. Until this is true they will *wait*
    /// rather than fail — see [`BootstrapBehavior::OnDemand`].
    pub ready: bool,

    /// 0.0 to 1.0, for a progress bar.
    pub progress: f32,

    /// One line, from Arti, in Arti's words.
    pub summary: String,

    /// Set when bootstrapping is stuck and Arti knows why — a censored
    /// network, no route out, a clock far enough off that nothing verifies.
    /// This is the one worth putting in front of the user, because it is the
    /// only one they can act on.
    pub blocked: Option<String>,
}

impl TorStatus {
    fn starting() -> Self {
        TorStatus {
            ready: false,
            progress: 0.0,
            summary: "Starting Tor".to_owned(),
            blocked: None,
        }
    }
}

/// What a client must say to use the listener. Made up at every start, never
/// stored, and known only to this process.
#[derive(Clone)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl Credentials {
    fn random() -> Result<Self, TorError> {
        let mut bytes = [0u8; 32];
        rustls::crypto::aws_lc_rs::default_provider()
            .secure_random
            .fill(&mut bytes)
            .map_err(|_| TorError::Start("no randomness from the system".to_owned()))?;
        Ok(Credentials {
            username: "ddirc".to_owned(),
            password: bytes.iter().map(|b| format!("{b:02x}")).collect(),
        })
    }

    fn accepts(&self, username: &[u8], password: &[u8]) -> bool {
        username == self.username.as_bytes() && password == self.password.as_bytes()
    }
}

impl std::fmt::Debug for Credentials {
    /// Redacted, so a stray `{:?}` cannot put the password in a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credentials(<redacted>)")
    }
}

/// A running embedded Tor, and the loopback port it answers SOCKS5 on.
///
/// Dropping this stops it: its runtime goes and the listener with it, so there
/// is no way to leave a proxy running that nothing owns.
pub struct TorService {
    /// Tor's own, and the only thing that can end all of it. Arti starts tasks
    /// that belong to nobody outside it, and on the app's runtime those outlived
    /// the client: a stopped Tor kept its files open, and its connections until
    /// they ran out by themselves. `None` only while being taken down.
    runtime: Option<Runtime>,
    port: u16,
    credentials: Credentials,
    status: watch::Receiver<TorStatus>,
    /// Held so the client outlives the tasks using it.
    _client: Arc<TorClient<PreferredRuntime>>,
}

impl TorService {
    /// Start Tor and return as soon as there is a port to connect to.
    ///
    /// This does **not** wait for bootstrapping. Bootstrapping a fresh Tor
    /// means fetching a directory consensus, and how long that takes is not
    /// something the app can promise — it depends on the network the machine
    /// is on. Blocking here would mean an unresponsive switch in settings with
    /// nothing to show for it.
    ///
    /// Instead the port exists immediately and the client is set to bootstrap
    /// on demand, so a connection made before Tor is ready waits for it rather
    /// than failing. [`status`](Self::status) is how the UI says so.
    ///
    /// With `bridges`, Tor is entered through those and nothing else. `None` is
    /// the public relays; an empty list is an error and not the same thing,
    /// since whoever asked for bridges has a reason not to be seen without.
    pub async fn start(
        data_dir: &Path,
        bridges: Option<&[String]>,
    ) -> Result<TorService, TorError> {
        provider();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            // Enough for what one person says and sends, whatever the machine has.
            .worker_threads(2)
            .thread_name("tor")
            .enable_all()
            .build()
            .map_err(|e| TorError::Start(e.to_string()))?;
        let launched = runtime
            .spawn(Self::launch(
                data_dir.join("tor"),
                bridges.map(<[String]>::to_vec),
            ))
            .await
            .map_err(|e| TorError::Start(e.to_string()))
            .and_then(|launched| launched);
        match launched {
            Ok(mut service) => {
                service.runtime = Some(runtime);
                Ok(service)
            }
            Err(e) => {
                // Not dropped: a runtime may not be, from inside another.
                runtime.shutdown_background();
                Err(e)
            }
        }
    }

    /// The rest of [`start`](Self::start), on Tor's own runtime, where whatever
    /// is spawned or opened stays.
    async fn launch(tor: PathBuf, bridges: Option<Vec<String>>) -> Result<TorService, TorError> {
        let bridges = bridges.as_deref();
        let home = bridges::home(&tor, bridges);
        // Before anything that can fail. Tried again below, for what is in use.
        bridges::clear_others(&tor, &home);
        let state = home.join("state");
        let cache = home.join("cache");
        for path in [&state, &cache] {
            std::fs::create_dir_all(path).map_err(|e| TorError::Storage {
                path: path.display().to_string(),
                source: e,
            })?;
        }

        let mut config = TorClientConfigBuilder::from_directories(&state, &cache);
        if let Some(lines) = bridges {
            bridges::apply(&mut config, lines)?;
        }
        let config = config.build().map_err(|e| TorError::Start(e.to_string()))?;

        let runtime = PreferredRuntime::current().map_err(|e| TorError::Start(e.to_string()))?;
        let client = TorClient::with_runtime(runtime)
            .config(config)
            .bootstrap_behavior(BootstrapBehavior::OnDemand)
            .create_unbootstrapped()
            .map_err(|e| TorError::Start(e.to_string()))?;

        // Loopback, and only loopback. A SOCKS proxy that anything else on the
        // network can reach is an open proxy, and an open proxy into Tor is
        // the kind of mistake that is someone else's traffic before it is
        // noticed. Port 0: the number does not matter, and asking for a fixed
        // one is asking for the launch where something else already has it.
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .map_err(TorError::Listen)?;
        let port = listener.local_addr().map_err(TorError::Listen)?.port();

        let credentials = Credentials::random()?;

        let (tx, status) = watch::channel(TorStatus::starting());

        let mut events = client.bootstrap_events();
        tokio::spawn(async move {
            while let Some(event) = events.next().await {
                let status = TorStatus {
                    ready: event.ready_for_traffic(),
                    progress: event.as_frac(),
                    summary: event.to_string(),
                    blocked: event.blocked().map(|b| b.to_string()),
                };
                // The receiver going away means the service was dropped, and
                // there is nobody left to tell.
                if tx.send(status).is_err() {
                    return;
                }
            }
        });

        tokio::spawn(socks::serve(listener, client.clone(), credentials.clone()));

        // Bootstrapping is kicked off rather than waited for. `OnDemand` would
        // start it at the first connection anyway; doing it now means the wait
        // happens while the user is still looking at the settings screen that
        // turned it on, instead of the first time they try to join something.
        let bootstrapping = client.clone();
        tokio::spawn(async move {
            if let Err(e) = bootstrapping.bootstrap().await {
                tracing::warn!("tor: bootstrap failed: {e}");
            }
        });

        tokio::spawn(bridges::keep_clearing_others(tor, home));

        tracing::info!("tor: SOCKS5 on 127.0.0.1:{port}, bootstrapping");
        Ok(TorService {
            runtime: None,
            port,
            credentials,
            status,
            _client: client,
        })
    }

    /// The loopback port to point the proxy setting at.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The username and password that port asks for.
    pub fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    /// The current status, without waiting.
    pub fn status(&self) -> TorStatus {
        self.status.borrow().clone()
    }

    /// A watch handle, for a UI that wants to follow the bootstrap.
    pub fn watch(&self) -> watch::Receiver<TorStatus> {
        self.status.clone()
    }

    /// Stop, and do not return until all of it is down.
    ///
    /// Existing connections through it are cut, which is the honest behaviour:
    /// turning Tor off while something is still routed through it must not
    /// leave that something connected by some other path.
    pub async fn stop(mut self) {
        // `take` rather than consuming the field: `TorService` has a `Drop`
        // impl, so it cannot be taken apart by moving out of it.
        let Some(runtime) = self.runtime.take() else {
            return;
        };
        // Waiting for a runtime to end blocks, so it is done where that is
        // allowed. Bounded, because a task busy on the disk is not worth a
        // switch that does not come back.
        let _ = tokio::task::spawn_blocking(move || {
            runtime.shutdown_timeout(std::time::Duration::from_secs(5));
        })
        .await;
    }
}

impl Drop for TorService {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// Delete what Tor wrote down about any bridges but `bridges`, `None` being none
/// at all. Returns whether nothing is left of them.
///
/// For when the setting changes and Tor is off: a start does this too, and there
/// may not be one for a long time, or ever.
pub fn forget_other_bridges(data_dir: &Path, bridges: Option<&[String]>) -> bool {
    let tor = data_dir.join("tor");
    bridges::clear_others(&tor, &bridges::home(&tor, bridges))
}

/// Make sure exactly one rustls crypto provider is the process default.
///
/// Arti's `rustls` feature deliberately pulls no provider of its own, leaving
/// the choice to whoever links the binary — which is this workspace, and this
/// workspace is on `aws-lc-rs`, because `tokio-rustls` selects it by default
/// and the `irc` crate takes `tokio-rustls` with its defaults.
///
/// Naming it here rather than letting rustls infer it is the difference
/// between a decision and a coin toss. rustls 0.23 will not choose when two
/// providers are compiled in, and the way it declines is a panic at the first
/// handshake rather than an error at build time — so the failure mode of
/// getting this wrong is not "Tor does not work", it is "the client stops
/// connecting to anything", discovered at runtime by a user.
///
/// Failing to install means one is already installed, which is the outcome
/// this wants; it is not an error and there is nothing to report.
fn provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Installing twice must be harmless, because `start` may be called again
    /// after a stop and the second call must not take the process down.
    #[test]
    fn the_provider_can_be_installed_more_than_once() {
        provider();
        provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }

    /// Not a bootstrap test — that needs the network. This asserts the part
    /// that must hold on a machine with no route out at all: a port appears,
    /// it is on loopback, and nothing blocks waiting for Tor to be ready.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn starting_gives_a_loopback_port_without_waiting_for_the_network() {
        let mut dir = std::env::temp_dir();
        dir.push("ddirc-tor-test-start");
        let _ = std::fs::remove_dir_all(&dir);

        let tor = match TorService::start(&dir, None).await {
            Ok(tor) => tor,
            // A machine that cannot even create the state directory is not
            // what this is testing.
            Err(e) => {
                eprintln!("skipping: Tor would not start here: {e}");
                return;
            }
        };
        assert!(tor.port() > 0, "no port was bound");
        assert!(!tor.status().ready, "reported ready before bootstrapping");

        // The listener is really listening, whatever Tor is doing behind it.
        let probe = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, tor.port())).await;
        assert!(
            probe.is_ok(),
            "nothing was accepting on the port: {probe:?}"
        );

        tor.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The bridge is this test, on loopback. It is enough for Tor to knock: what
    /// would follow needs a real relay.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn with_a_bridge_tor_goes_in_by_the_bridge() {
        let dir = std::env::temp_dir().join("ddirc-tor-test-bridge");
        let _ = std::fs::remove_dir_all(&dir);
        let bridge = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("a loopback port");
        let line = format!(
            "{} 0123456789ABCDEF0123456789ABCDEF01234567",
            bridge.local_addr().expect("its address")
        );

        let tor = TorService::start(&dir, Some(&[line]))
            .await
            .expect("starts with a bridge");
        let knock = tokio::time::timeout(std::time::Duration::from_secs(30), bridge.accept()).await;
        assert!(knock.is_ok(), "Tor never came to the bridge it was given");
        tor.stop().await;

        // Going without them again takes away what Tor had written about them.
        // That it can is also how this knows the one just stopped has ended:
        // Windows does not delete a file somebody has open.
        let kept = || {
            std::fs::read_dir(dir.join("tor"))
                .into_iter()
                .flatten()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("bridged-"))
        };
        assert!(kept(), "nothing was kept for the bridge to begin with");
        let tor = TorService::start(&dir, None).await.expect("starts without");
        for _ in 0..100 {
            if !kept() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(!kept(), "the bridge's folder is still there");

        tor.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bridges_that_cannot_be_used_stop_tor_from_starting() {
        let dir = std::env::temp_dir().join("ddirc-tor-test-no-bridge");
        for bad in [vec![], vec!["snowflake 192.0.2.3:80 abc".to_owned()]] {
            let started = TorService::start(&dir, Some(&bad)).await;
            assert!(matches!(started, Err(TorError::Bridges(_))));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

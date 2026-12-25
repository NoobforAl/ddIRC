//! A SOCKS5 listener on loopback, with Tor on the other side of it.
//!
//! The app already knows how to talk to a SOCKS5 proxy — that is how it has
//! reached Tor since the day the proxy setting existed, and it is what every
//! test of that path exercises. Bundling Tor therefore does not need a new way
//! for a connection to leave the app; it needs the proxy to be *here* instead
//! of somewhere the user was expected to have installed.
//!
//! So this speaks the same protocol the external Tor daemon speaks, on a port
//! the app chose, and the connection path above it does not change at all.
//! Nothing else was worth the alternative: giving the core a second transport
//! would mean a second implementation of connect, of proxy reporting, and of
//! every failure message about them, all to reach the same circuits.
//!
//! Only `CONNECT` is implemented. `BIND` and `UDP ASSOCIATE` are refused with
//! the code that says so, because Tor cannot carry either and answering as if
//! it could is worse than answering no.

use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use arti_client::{DataStream, StreamPrefs, TorClient};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tor_rtcompat::PreferredRuntime;

use crate::Credentials;

const VERSION: u8 = 5;
/// RFC 1929: a username and a password.
const USER_PASS: u8 = 0x02;
/// The version of that sub-negotiation, which is not SOCKS's own.
const USER_PASS_VERSION: u8 = 0x01;
const USER_PASS_OK: u8 = 0x00;
const USER_PASS_REFUSED: u8 = 0x01;
const NO_ACCEPTABLE: u8 = 0xFF;

const CMD_CONNECT: u8 = 0x01;

const ATYP_V4: u8 = 0x01;
const ATYP_DOMAIN: u8 = 0x03;
const ATYP_V6: u8 = 0x04;

const REP_OK: u8 = 0x00;
const REP_FAILED: u8 = 0x01;
const REP_UNREACHABLE: u8 = 0x04;
const REP_CMD_UNSUPPORTED: u8 = 0x07;
const REP_ATYP_UNSUPPORTED: u8 = 0x08;

/// How long a client may take to say where it wants to go. Both ends are this
/// process, so the honest answer is milliseconds; what this bounds is something
/// else on the machine opening sockets here and holding them.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to wait after a failed `accept` before trying again.
const ACCEPT_PAUSE: Duration = Duration::from_millis(200);

/// Accept until dropped, one task and one circuit per connection.
pub async fn serve(
    listener: TcpListener,
    client: Arc<TorClient<PreferredRuntime>>,
    credentials: Credentials,
) {
    serve_with(listener, credentials, move |host, port| {
        open(client.clone(), host, port)
    })
    .await;
}

/// [`serve`], with the way out left to the caller so that a test can supply one.
///
/// Never returns; it ends by being dropped, and every connection it accepted
/// ends with it. That is why they are held in a set here: a spawned task nobody
/// owns outlives the listener, so switching Tor off used to leave the networks
/// already connected through it connected through it.
async fn serve_with<F, Fut, S>(listener: TcpListener, credentials: Credentials, connect: F)
where
    F: Fn(String, u16) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Option<S>> + Send + 'static,
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let shared = Arc::new((credentials, connect));
    let mut connections = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            // Collected as they finish, or the set would grow for as long as
            // the app is open.
            Some(_) = connections.join_next() => continue,
        };
        let (socket, from) = match accepted {
            Ok(accepted) => accepted,
            Err(e) => {
                // Not the end of the listener. What fails here is one accept: a
                // client that gave up first, or a process briefly out of file
                // descriptors. Returning left Tor "Ready" in settings with
                // nothing answering on its port.
                tracing::warn!("tor: the SOCKS listener could not accept: {e}");
                tokio::time::sleep(ACCEPT_PAUSE).await;
                continue;
            }
        };
        let shared = shared.clone();
        connections.spawn(async move {
            let (credentials, connect) = &*shared;
            if let Err(e) = handle(socket, credentials, connect).await {
                // Debug, not warn: a client that hangs up mid-handshake is
                // ordinary, and this is the app talking to itself.
                tracing::debug!("tor: SOCKS connection from {from} ended: {e}");
            }
        });
    }
}

/// The way out: a circuit through Tor, or `None` if it cannot get there.
async fn open(
    client: Arc<TorClient<PreferredRuntime>>,
    host: String,
    port: u16,
) -> Option<DataStream> {
    // A circuit per connection.
    //
    // Each network the app is connected to gets its own path through the
    // network, so two networks cannot be tied together by having arrived at
    // the same exit at the same moment. IRC connections are few and long
    // lived, which is exactly the shape where this costs almost nothing — the
    // usual objection to isolating every stream is a browser opening hundreds.
    let mut prefs = StreamPrefs::new();
    prefs.isolate_every_stream();

    client
        .connect_with_prefs((host.as_str(), port), &prefs)
        .await
        .inspect_err(|e| tracing::debug!("tor: could not reach {host}:{port}: {e}"))
        .ok()
}

async fn handle<F, Fut, S>(
    mut inbound: TcpStream,
    credentials: &Credentials,
    connect: &F,
) -> io::Result<()>
where
    F: Fn(String, u16) -> Fut,
    Fut: Future<Output = Option<S>>,
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Nagle off for the same reason as everywhere else here: what travels over
    // this is IRC, which is small messages that matter immediately.
    let _ = inbound.set_nodelay(true);

    let asked = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        greet(&mut inbound, credentials).await?;
        request(&mut inbound).await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no request arrived"))??;
    let Some((host, port)) = asked else {
        // `request` has already sent the reply saying why.
        return Ok(());
    };

    let Some(mut stream) = connect(host, port).await else {
        reply(&mut inbound, REP_UNREACHABLE).await?;
        return Ok(());
    };
    // The bound address in the reply is `0.0.0.0:0`, and truthfully so: there
    // is no local socket to name, because the far end of this is a circuit.
    reply(&mut inbound, REP_OK).await?;

    tokio::io::copy_bidirectional(&mut inbound, &mut stream).await?;
    Ok(())
}

/// The method negotiation, and the username and password it asks for.
///
/// Loopback keeps the network out and does not keep the machine out: any other
/// program on it, and any other app on the phone, can open this port. Without a
/// password that is a free way into Tor under this app's name, and a way to
/// learn that the app is running it.
async fn greet(inbound: &mut TcpStream, credentials: &Credentials) -> io::Result<()> {
    let mut head = [0u8; 2];
    inbound.read_exact(&mut head).await?;
    if head[0] != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("not SOCKS5: version byte {}", head[0]),
        ));
    }
    let mut methods = vec![0u8; head[1] as usize];
    inbound.read_exact(&mut methods).await?;
    if !methods.contains(&USER_PASS) {
        inbound.write_all(&[VERSION, NO_ACCEPTABLE]).await?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the client offered no authentication method this proxy accepts",
        ));
    }
    inbound.write_all(&[VERSION, USER_PASS]).await?;

    let mut version = [0u8; 1];
    inbound.read_exact(&mut version).await?;
    let username = short_string(inbound).await?;
    let password = short_string(inbound).await?;
    if version[0] != USER_PASS_VERSION || !credentials.accepts(&username, &password) {
        inbound
            .write_all(&[USER_PASS_VERSION, USER_PASS_REFUSED])
            .await?;
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the client did not have this session's username and password",
        ));
    }
    inbound
        .write_all(&[USER_PASS_VERSION, USER_PASS_OK])
        .await?;
    Ok(())
}

/// One length byte, then that many bytes.
async fn short_string(inbound: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 1];
    inbound.read_exact(&mut len).await?;
    let mut bytes = vec![0u8; len[0] as usize];
    inbound.read_exact(&mut bytes).await?;
    Ok(bytes)
}

/// The CONNECT request, or `None` if it was refused — in which case the reply
/// saying so has already been written.
async fn request(inbound: &mut TcpStream) -> io::Result<Option<(String, u16)>> {
    let mut head = [0u8; 4];
    inbound.read_exact(&mut head).await?;
    if head[0] != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the request did not repeat the SOCKS version",
        ));
    }
    if head[1] != CMD_CONNECT {
        reply(inbound, REP_CMD_UNSUPPORTED).await?;
        return Ok(None);
    }

    let host = match head[3] {
        ATYP_V4 => {
            let mut octets = [0u8; 4];
            inbound.read_exact(&mut octets).await?;
            Ipv4Addr::from(octets).to_string()
        }
        // The one that matters. A hostname sent as a hostname is a hostname
        // Tor resolves at the exit; resolving it here first would put the
        // lookup on this machine's DNS, which is the leak this whole feature
        // exists to close.
        ATYP_DOMAIN => {
            let mut len = [0u8; 1];
            inbound.read_exact(&mut len).await?;
            let mut name = vec![0u8; len[0] as usize];
            inbound.read_exact(&mut name).await?;
            if let Ok(name) = String::from_utf8(name) {
                name
            } else {
                reply(inbound, REP_FAILED).await?;
                return Ok(None);
            }
        }
        ATYP_V6 => {
            let mut octets = [0u8; 16];
            inbound.read_exact(&mut octets).await?;
            Ipv6Addr::from(octets).to_string()
        }
        _ => {
            reply(inbound, REP_ATYP_UNSUPPORTED).await?;
            return Ok(None);
        }
    };

    let mut port = [0u8; 2];
    inbound.read_exact(&mut port).await?;
    Ok(Some((host, u16::from_be_bytes(port))))
}

async fn reply(inbound: &mut TcpStream, code: u8) -> io::Result<()> {
    inbound
        .write_all(&[VERSION, code, 0x00, ATYP_V4, 0, 0, 0, 0, 0, 0])
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A listener whose way out is an in-memory pipe that echoes, and the password
    /// it was given: made up for it, as the app does, not written here.
    async fn echoing() -> (u16, String, tokio::task::JoinHandle<()>) {
        let credentials = Credentials::random().unwrap();
        let password = credentials.password.clone();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let serving = tokio::spawn(serve_with(listener, credentials, |_, _| async {
            let (near, mut far) = tokio::io::duplex(64);
            tokio::spawn(async move {
                let mut byte = [0u8; 1];
                while far.read_exact(&mut byte).await.is_ok() {
                    if far.write_all(&byte).await.is_err() {
                        return;
                    }
                }
            });
            Some(near)
        }));
        (port, password, serving)
    }

    /// Greet and authenticate, returning what the listener said to the password.
    async fn log_in(port: u16, password: &str) -> (TcpStream, u8) {
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        socket.write_all(&[VERSION, 1, USER_PASS]).await.unwrap();
        let mut answer = [0u8; 2];
        socket.read_exact(&mut answer).await.unwrap();
        assert_eq!(answer, [VERSION, USER_PASS]);
        let mut auth = vec![USER_PASS_VERSION, 5];
        auth.extend(b"ddirc");
        auth.push(u8::try_from(password.len()).unwrap());
        auth.extend(password.as_bytes());
        socket.write_all(&auth).await.unwrap();
        socket.read_exact(&mut answer).await.unwrap();
        (socket, answer[1])
    }

    async fn tunnel(port: u16, password: &str) -> TcpStream {
        let (mut socket, answer) = log_in(port, password).await;
        assert_eq!(answer, USER_PASS_OK);
        let mut asked = vec![VERSION, CMD_CONNECT, 0, ATYP_DOMAIN, 11];
        asked.extend(b"example.org");
        asked.extend(6697u16.to_be_bytes());
        socket.write_all(&asked).await.unwrap();
        let mut replied = [0u8; 10];
        socket.read_exact(&mut replied).await.unwrap();
        assert_eq!(replied[1], REP_OK);
        socket.write_all(b"x").await.unwrap();
        let mut byte = [0u8; 1];
        socket.read_exact(&mut byte).await.unwrap();
        assert_eq!(&byte, b"x");
        socket
    }

    /// Whether the far end is gone, as opposed to merely quiet.
    async fn is_cut(socket: &mut TcpStream) -> bool {
        let mut byte = [0u8; 1];
        matches!(
            tokio::time::timeout(Duration::from_secs(5), socket.read(&mut byte)).await,
            Ok(Ok(0) | Err(_))
        )
    }

    #[tokio::test]
    async fn stopping_the_listener_cuts_the_connections_it_carried() {
        let (port, password, serving) = echoing().await;
        let mut socket = tunnel(port, &password).await;
        serving.abort();
        assert!(is_cut(&mut socket).await, "Tor is off and this is still up");
    }

    #[tokio::test]
    async fn one_connection_ending_leaves_the_others_and_the_listener() {
        let (port, password, _serving) = echoing().await;
        let first = tunnel(port, &password).await;
        let mut second = tunnel(port, &password).await;
        drop(first);
        second.write_all(b"y").await.unwrap();
        let mut byte = [0u8; 1];
        second.read_exact(&mut byte).await.unwrap();
        assert_eq!(&byte, b"y");
        tunnel(port, &password).await;
    }

    #[tokio::test]
    async fn another_program_on_this_machine_is_turned_away() {
        let (port, _password, _serving) = echoing().await;
        let another = Credentials::random().unwrap().password;
        let (mut socket, answer) = log_in(port, &another).await;
        assert_ne!(answer, USER_PASS_OK);
        assert!(is_cut(&mut socket).await);

        // And one that offers no password at all.
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        socket.write_all(&[VERSION, 1, 0]).await.unwrap();
        let mut answer = [0u8; 2];
        socket.read_exact(&mut answer).await.unwrap();
        assert_eq!(answer, [VERSION, NO_ACCEPTABLE]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_never_asks_for_anything_is_dropped() {
        let (port, _password, _serving) = echoing().await;
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let mut byte = [0u8; 1];
        let read = tokio::time::timeout(HANDSHAKE_TIMEOUT * 3, socket.read(&mut byte)).await;
        assert!(matches!(read, Ok(Ok(0) | Err(_))), "{read:?}");
    }
}

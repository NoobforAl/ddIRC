//! Reaching a server that has more than one address.
//!
//! Not in the published crate; see `README.md`.

use std::{future::Future, io, net::SocketAddr, time::Duration};

use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::net::{lookup_host, TcpStream};

/// How long an address has to answer before the next is tried beside it. What
/// RFC 8305 ("Happy Eyeballs") recommends.
const HEAD_START: Duration = Duration::from_millis(250);

/// Connect to `host`, at whichever of its addresses answers first.
///
/// `TcpStream::connect` tries them one after another, and gives each as long as
/// the system does: about 20 seconds on Windows, about two minutes on Linux and
/// Android. A name's IPv6 address usually comes first, so on a network where
/// IPv6 goes nowhere the working IPv4 one was reached late or, with a limit on
/// the whole attempt, never.
pub async fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    connect_any(lookup_host((host, port)).await?).await
}

/// The same for addresses already looked up, best first.
pub async fn connect_any(
    addresses: impl IntoIterator<Item = SocketAddr>,
) -> io::Result<TcpStream> {
    first(addresses.into_iter().map(TcpStream::connect)).await
}

/// The first of `attempts` to succeed. Each is started when the one before it
/// has failed or has had its head start, and the rest are dropped at the end.
pub async fn first<T, F>(attempts: impl IntoIterator<Item = F>) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    let mut waiting = attempts.into_iter();
    let mut running = FuturesUnordered::new();
    let mut failure = None;
    loop {
        let more = match waiting.next() {
            Some(attempt) => {
                running.push(attempt);
                true
            }
            None => false,
        };
        // Until something fails and leaves nothing running, or time is up for
        // the newest.
        let answer = if more {
            match tokio::time::timeout(HEAD_START, running.next()).await {
                Ok(answer) => answer,
                Err(_) => continue,
            }
        } else {
            running.next().await
        };
        match answer {
            Some(Ok(done)) => return Ok(done),
            Some(Err(e)) => {
                failure.get_or_insert(e);
            }
            None => {
                return Err(failure.unwrap_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "the name has no address")
                }))
            }
        }
    }
}

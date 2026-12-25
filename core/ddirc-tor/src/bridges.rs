//! Bridges: ways into Tor that are not on the public list of relays.
//!
//! Somebody watching a connection can tell Tor is being used by looking the
//! address up in that list, and can block it the same way. A bridge is a relay
//! that is not on it.
//!
//! Plain bridges only. `obfs4`, Snowflake and the others also disguise what the
//! traffic looks like, and each needs a separate program that arti starts and
//! talks to; none is shipped with this app. A line for one is refused by name,
//! with the reason, rather than with a parse error.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use arti_client::config::{BoolOrAuto, BridgeConfigBuilder, TorClientConfigBuilder};

/// More than anybody has. Tor's own bridge service hands out two or three at a
/// time.
const MOST: usize = 32;

/// Longer than any plain bridge line, which is an address and two fingerprints.
const LONGEST: usize = 512;

/// A line that cannot be used, by its number and never by its contents: a
/// bridge's address is what somebody using one is trying not to have written
/// down, and an error message is what ends up in a log.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BridgeError {
    #[error("There is no bridge here. Paste one bridge per line.")]
    None,

    #[error("That is more bridges than can be used; keep it to {MOST}.")]
    TooMany,

    #[error(
        "Line {line} is a bridge of a kind that needs an extra program ({transport}), which ddIRC \
         does not have. Only plain bridges work here: an address, a port and a fingerprint."
    )]
    NeedsTransport { line: usize, transport: String },

    #[error(
        "Line {line} is not a bridge. A plain one is an address, a port and a fingerprint of 40 \
         letters and digits, such as 192.0.2.10:443 0123456789ABCDEF0123456789ABCDEF01234567."
    )]
    Malformed { line: usize },
}

/// Take what somebody pasted apart into bridge lines, or say which is wrong.
///
/// Blank lines and `#` comments are skipped, which is how such lists are sent
/// around. One bad line refuses the lot: dropping it quietly would leave
/// somebody relying on fewer bridges than they think they have.
pub fn parse(text: &str) -> Result<Vec<String>, BridgeError> {
    let mut bridges: Vec<String> = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        read(line, index + 1)?;
        if bridges.iter().any(|known| known == line) {
            continue;
        }
        if bridges.len() == MOST {
            return Err(BridgeError::TooMany);
        }
        bridges.push(line.to_owned());
    }
    if bridges.is_empty() {
        return Err(BridgeError::None);
    }
    Ok(bridges)
}

fn read(line: &str, number: usize) -> Result<BridgeConfigBuilder, BridgeError> {
    if let Some(transport) = transport(line) {
        return Err(BridgeError::NeedsTransport {
            line: number,
            transport,
        });
    }
    let malformed = BridgeError::Malformed { line: number };
    if line.len() > LONGEST {
        return Err(malformed);
    }
    let bridge: BridgeConfigBuilder = line.parse().map_err(|_| malformed.clone())?;
    // Parsing checks the words, building checks that they make a bridge.
    bridge.build().map_err(|_| malformed)?;
    Ok(bridge)
}

/// The kind of disguise a line asks for, if it asks for one: the word where a
/// plain bridge has its address.
fn transport(line: &str) -> Option<String> {
    let mut words = line.split_ascii_whitespace();
    let mut word = words.next()?;
    if word.eq_ignore_ascii_case("bridge") {
        word = words.next()?;
    }
    // Only something shaped like a name, and only when an address follows it, so
    // that a sentence pasted by mistake is not called a kind of bridge.
    let named = word.len() <= 32
        && word.starts_with(|c: char| c.is_ascii_alphabetic())
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (named && words.next().is_some_and(|next| next.contains(':'))).then(|| word.to_owned())
}

/// What a folder belonging to one set of bridges is called, before its number.
const HOME: &str = "bridged-";

/// Where under `tor` to keep what arti writes.
///
/// Arti notes the bridges it uses in its state and their descriptors in its
/// cache, in the clear. It has to have those while they are in use. Left in the
/// one folder, though, a bridge somebody had stopped using would stay written
/// down for good, so each set gets a folder of its own, for [`clear_others`] to
/// remove.
pub(crate) fn home(tor: &Path, bridges: Option<&[String]>) -> PathBuf {
    let Some(lines) = bridges else {
        return tor.to_path_buf();
    };
    let mut hasher = DefaultHasher::new();
    lines.hash(&mut hasher);
    tor.join(format!("{HOME}{:016x}", hasher.finish()))
}

/// Remove what was kept for any bridges but those whose [`home`] is `mine`.
/// Returns whether nothing is left.
///
/// Done at every start rather than when the setting changes, so that a removal
/// that failed or was interrupted is made good by the next one.
pub(crate) fn clear_others(tor: &Path, mine: &Path) -> bool {
    let mut clear = true;
    for entry in std::fs::read_dir(tor).into_iter().flatten().flatten() {
        let theirs = entry.file_name().to_string_lossy().starts_with(HOME);
        if theirs && entry.path() != mine {
            clear &= std::fs::remove_dir_all(entry.path()).is_ok();
        }
    }
    clear
}

/// [`clear_others`], until it has worked. A Tor that was stopped a moment ago can
/// still have its files open, and Windows does not delete an open file.
pub(crate) async fn keep_clearing_others(tor: PathBuf, mine: PathBuf) {
    for _ in 0..30 {
        if clear_others(&tor, &mine) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    tracing::warn!(
        "tor: what was kept for earlier bridges is still there; the next start tries again"
    );
}

/// Make `config` use `lines` and nothing else to get into Tor.
///
/// Set outright rather than left on "automatic", under which a list that had
/// somehow come to nothing would mean the public relays.
pub(crate) fn apply(
    config: &mut TorClientConfigBuilder,
    lines: &[String],
) -> Result<(), BridgeError> {
    let lines = parse(&lines.join("\n"))?;
    config.bridges().enabled(BoolOrAuto::Explicit(true));
    for (index, line) in lines.iter().enumerate() {
        let bridge = read(line, index + 1)?;
        config.bridges().bridges().push(bridge);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &str = "192.0.2.10:443 0123456789ABCDEF0123456789ABCDEF01234567";

    #[test]
    fn plain_bridges_are_taken_as_they_are_sent_around() {
        let text = format!(
            "# from a friend\r\n\r\n  {PLAIN}  \r\nBridge [2001:db8::1]:9001 \
             89ABCDEF0123456789ABCDEF0123456789ABCDEF\n{PLAIN}\n"
        );
        let bridges = parse(&text).expect("both are bridges");
        assert_eq!(bridges.len(), 2, "the repeated one counts once");
        assert_eq!(bridges[0], PLAIN);
    }

    #[test]
    fn a_disguised_bridge_is_refused_by_name() {
        let text = format!(
            "{PLAIN}\nobfs4 192.0.2.55:38114 0123456789ABCDEF0123456789ABCDEF01234567 \
             cert=abc iat-mode=0"
        );
        assert_eq!(
            parse(&text),
            Err(BridgeError::NeedsTransport {
                line: 2,
                transport: "obfs4".to_owned()
            })
        );
    }

    #[test]
    fn a_line_that_is_not_a_bridge_is_named_and_not_repeated() {
        for bad in [
            "192.0.2.10:443",
            "192.0.2.10 0123456789ABCDEF0123456789ABCDEF01234567",
            "bridge.example.org:443 0123456789ABCDEF0123456789ABCDEF01234567",
            "192.0.2.10:443 0123",
            "192.0.2.10:443 0123456789ABCDEF0123456789ABCDEF01234567 a=b",
            "please use this one",
        ] {
            let error = parse(&format!("{PLAIN}\n{bad}")).expect_err(bad);
            assert_eq!(error, BridgeError::Malformed { line: 2 }, "{bad}");
        }
        let long = format!("{PLAIN} {}", "A".repeat(LONGEST));
        assert_eq!(parse(&long), Err(BridgeError::Malformed { line: 1 }));
    }

    #[test]
    fn nothing_is_not_a_list_of_bridges() {
        assert_eq!(parse(" \n# none\n"), Err(BridgeError::None));
        let mut config = TorClientConfigBuilder::default();
        assert_eq!(apply(&mut config, &[]), Err(BridgeError::None));
    }

    #[test]
    fn what_was_kept_for_other_bridges_is_cleared_away() {
        let tor = std::env::temp_dir().join("ddirc-tor-test-homes");
        let _ = std::fs::remove_dir_all(&tor);
        let public = tor.join("state");
        std::fs::create_dir_all(&public).expect("a folder");

        let first = home(&tor, Some(&[PLAIN.to_owned()]));
        std::fs::create_dir_all(first.join("state")).expect("a folder");
        assert!(clear_others(&tor, &home(&tor, Some(&[PLAIN.to_owned()]))));
        assert!(first.exists(), "its own is kept from one start to the next");

        let second = home(&tor, Some(&["192.0.2.11:443 another".to_owned()]));
        std::fs::create_dir_all(&second).expect("a folder");
        assert!(clear_others(&tor, &second));
        assert!(!first.exists(), "changed bridges leave nothing behind");

        assert!(clear_others(&tor, &home(&tor, None)));
        assert!(!second.exists(), "nor does going without");
        assert!(public.exists(), "and the rest is not touched");
        let _ = std::fs::remove_dir_all(&tor);
    }

    #[test]
    fn there_is_a_limit() {
        let many: Vec<String> = (0..=MOST)
            .map(|i| format!("192.0.2.{i}:443 0123456789ABCDEF0123456789ABCDEF01234567"))
            .collect();
        assert_eq!(parse(&many.join("\n")), Err(BridgeError::TooMany));
    }
}

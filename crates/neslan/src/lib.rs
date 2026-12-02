//! # neslan — a neslet agent and a client on the same network
//!
//! A self-hosted box has no control plane to hand out tickets, so a client on
//! its network asks the agent directly: who plays here, what is installed,
//! start this one. This crate is what both ends agree that conversation is,
//! and nothing else -- no sockets, no discovery. The agent serves it
//! (`neslet agent --lan`), and `nesclient::lan` speaks it for every client app.
//!
//! # On the wire
//!
//! An iroh connection on [`ALPN`], found through DNS-SD under [`MDNS_SERVICE`].
//! Each request is one bidirectional stream: the client writes one JSON
//! [`Request`] and finishes its side, the agent writes one JSON [`Response`]
//! and finishes its own. A stream per request rather than lines on one stream,
//! because a stream is nearly free and a slow `Play` then holds up nothing
//! else the client asks meanwhile.
//!
//! # Growing it
//!
//! A request the agent does not know is answered with an [`Response::Error`],
//! not a dropped connection, so a newer client meets an older agent with a
//! message rather than a hang. Optional abilities are named in
//! [`Hello::features`], which a client checks before offering them. A change
//! that would break an existing client is a new ALPN.

use serde::{Deserialize, Serialize};

/// The ALPN the agent's LAN surface accepts on.
pub const ALPN: &[u8] = b"nestri/lan/1";

/// The DNS-SD service type agents announce under.
///
/// Ordinary DNS-SD -- PTR, SRV, TXT, A/AAAA -- rather than iroh's own mDNS
/// variant, which sends no PTR answers and so is invisible to a Bonjour
/// gateway forwarding services between VLANs, and to a phone's own service
/// browser. The SRV record carries the LAN endpoint's UDP port, and the TXT
/// record [`TXT_ID`] its endpoint id: what a client needs to dial it.
pub const MDNS_SERVICE: &str = "_nestri-lan._udp.local.";

/// TXT key: the agent's iroh endpoint id, as its usual string.
pub const TXT_ID: &str = "id";

/// TXT key: what to call the host, the same as [`Hello::name`].
pub const TXT_NAME: &str = "name";

/// TXT key: [`PROTOCOL`], so a client can skip an agent it cannot talk to
/// without dialling it.
pub const TXT_PROTOCOL: &str = "protocol";

/// The protocol revision within [`ALPN`], for [`Hello::protocol`]. Raised for
/// additions; a break is a new ALPN instead.
pub const PROTOCOL: u32 = 1;

/// Largest request or response either side reads. A game list of a few
/// thousand entries is a few hundred kilobytes; this is a bound against a peer
/// that never stops writing, not a size anything should approach.
pub const MAX_MESSAGE: usize = 4 * 1024 * 1024;

/// The PIN that `dev-local` always answers to. That user is for development,
/// never for a person's own games, and a PIN nobody can forget is the point.
pub const DEV_USER: &str = "dev-local";
pub const DEV_PIN: &str = "0000";

/// Shortest and longest PIN a user may set.
pub const PIN_DIGITS: std::ops::RangeInclusive<usize> = 4..=8;

/// One thing a client asks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    /// Who this agent is. Asked first: discovery yields only an endpoint id.
    Hello,
    /// The users who play on this host.
    Users,
    /// The games on this host.
    Games,
    /// Start a game as a user, and answer with somewhere to stream it from.
    ///
    /// Answered once the box has an address, which is after a boot: expect a
    /// minute, not a second.
    Play {
        /// `steam:<app>` or `local:<name>`, as [`Game::game`] gave it.
        game: String,
        user_id: String,
        pin: String,
    },
    /// The sessions started over the LAN that are still running.
    Sessions,
    /// The current ticket of a running session.
    Resume {
        session: String,
        user_id: String,
        pin: String,
    },
    /// End a running session.
    Stop {
        session: String,
        user_id: String,
        pin: String,
    },
}

/// The agent's answer to one [`Request`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Response {
    Ok(serde_json::Value),
    /// The request arrived and was refused, with a reason a person can read.
    Error {
        message: String,
    },
}

/// What [`Request::Hello`] answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// What to call this host in a list.
    pub name: String,
    /// See [`PROTOCOL`].
    pub protocol: u32,
    /// Optional abilities this agent has. None are defined yet.
    #[serde(default)]
    pub features: Vec<String>,
}

/// One entry of [`Request::Users`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub user_id: String,
    /// Whether the user can be played as from here. A user without a PIN
    /// cannot: turning the LAN surface on must not open every account.
    pub has_pin: bool,
}

/// One entry of [`Request::Games`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Game {
    /// `steam:<app>` or `local:<name>`: what [`Request::Play`] takes.
    pub game: String,
    /// What to show for it.
    pub name: String,
    /// Whether a build is on the host. Always true today; there so a list
    /// that one day includes what could be fetched does not change shape.
    #[serde(default = "yes")]
    pub installed: bool,
    /// Whether the agent knows how to start it.
    pub launchable: bool,
    /// Why not, when it is not.
    #[serde(default)]
    pub why_not: Option<String>,
}

fn yes() -> bool {
    true
}

/// What [`Request::Play`] answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Played {
    /// What to name it by in [`Request::Resume`] and [`Request::Stop`].
    pub session: String,
    /// A `nestri:` ticket to stream from.
    pub ticket: String,
}

/// One entry of [`Request::Sessions`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub session: String,
    pub game: String,
    pub user_id: String,
}

/// What [`Request::Resume`] answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resumed {
    pub ticket: String,
}

/// Whether `pin` is the shape of a PIN: digits only, of an allowed length.
pub fn is_pin_shaped(pin: &str) -> bool {
    PIN_DIGITS.contains(&pin.len()) && pin.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_tagged_by_operation() {
        let text = serde_json::to_string(&Request::Play {
            game: "steam:480".into(),
            user_id: "u".into(),
            pin: "1234".into(),
        })
        .unwrap();
        assert_eq!(
            text,
            r#"{"op":"play","game":"steam:480","user_id":"u","pin":"1234"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::Hello).unwrap(),
            r#"{"op":"hello"}"#
        );
    }

    /// An agent meeting a request from a newer client must be able to tell it
    /// apart from garbage, so it can answer instead of hanging up.
    #[test]
    fn an_unknown_request_fails_to_parse_rather_than_passing_as_another() {
        assert!(serde_json::from_str::<Request>(r#"{"op":"fetch","game":"steam:1"}"#).is_err());
    }

    /// A game entry from an agent older than `installed` still reads, as
    /// installed: that is all an older agent ever listed.
    #[test]
    fn a_game_without_installed_reads_as_installed() {
        let game: Game =
            serde_json::from_str(r#"{"game":"steam:480","name":"Spacewar","launchable":true}"#)
                .unwrap();
        assert!(game.installed);
        assert_eq!(game.why_not, None);
    }

    #[test]
    fn responses_round_trip() {
        for response in [
            Response::Ok(serde_json::json!({ "ticket": "nestri:x" })),
            Response::Error {
                message: "no".into(),
            },
        ] {
            let text = serde_json::to_string(&response).unwrap();
            assert_eq!(serde_json::from_str::<Response>(&text).unwrap(), response);
        }
    }

    #[test]
    fn a_pin_is_four_to_eight_digits() {
        assert!(is_pin_shaped("0000"));
        assert!(is_pin_shaped("12345678"));
        assert!(!is_pin_shaped("123"));
        assert!(!is_pin_shaped("123456789"));
        assert!(!is_pin_shaped("12a4"));
        assert!(!is_pin_shaped(""));
    }
}

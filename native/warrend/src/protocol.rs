//! The daemon IPC wire protocol.
//!
//! Byte-for-byte compatible with the Dart `warren_sdk_desktop` messages: a
//! length-prefixed (4-byte big-endian) UTF-8 JSON object with a `type`
//! discriminator. Field names match the Dart side (camelCase).

use std::fmt;

use serde::{Deserialize, Serialize};
use warren_sdk::transport::FatalCause;

/// A request from the app to the daemon.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Bind an identity and account API in the daemon.
    Configure {
        mnemonic: String,
        #[serde(rename = "apiBase")]
        api_base: String,
        #[serde(rename = "serverPubkeyPin")]
        server_pubkey_pin: String,
        #[serde(default, rename = "multihopRootPin")]
        multihop_root_pin: Option<String>,
        #[serde(default)]
        daita: bool,
        #[serde(default, rename = "daitaMachine")]
        daita_machine: Option<String>,
        // Defaults to true so an older client that omits the field keeps the
        // previous always-on IPv6 behaviour.
        #[serde(default = "default_true", rename = "requestIpv6")]
        request_ipv6: bool,
        // Lockdown mode: user-intended stops (disconnect, daemon stop) keep
        // the network BLOCKED instead of restoring it. Defaults off, the
        // pre-lockdown wire behaviour.
        #[serde(default)]
        lockdown: bool,
        /// The app's version. With the device's identifier and name, the
        /// daemon registers the app's own device (warren-core doc 115); an
        /// older client sends none and the daemon registers nothing.
        #[serde(default, rename = "appVersion")]
        app_version: Option<String>,
        #[serde(default, rename = "deviceId")]
        device_id: Option<String>,
        #[serde(default, rename = "deviceName")]
        device_name: Option<String>,
    },
    /// Bring up a system-VPN session to an exit (Ed25519 id from `listExits`).
    Connect {
        #[serde(rename = "exitPubkeyHex")]
        exit_pubkey_hex: String,
        #[serde(default = "default_true", rename = "dnsOverTunnel")]
        dns_over_tunnel: bool,
    },
    /// Tear the current session down.
    Disconnect,
}

const fn default_true() -> bool {
    true
}

/// Renders only the variant and its switches: a configure request carries the
/// mnemonic and the device's identity, and no identity material may reach a
/// log line.
impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Request::Configure {
                daita,
                request_ipv6,
                lockdown,
                ..
            } => f
                .debug_struct("Configure")
                .field("daita", daita)
                .field("request_ipv6", request_ipv6)
                .field("lockdown", lockdown)
                .finish_non_exhaustive(),
            Request::Connect {
                dns_over_tunnel, ..
            } => f
                .debug_struct("Connect")
                .field("dns_over_tunnel", dns_over_tunnel)
                .finish_non_exhaustive(),
            Request::Disconnect => f.write_str("Disconnect"),
        }
    }
}

/// An event from the daemon to the app.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A connection-state transition.
    State { state: ConnState },
    /// A redacted failure. The typed fields are present only when the engine
    /// typed the failure, so a client that predates them still reads the
    /// category and the message.
    Error {
        kind: String,
        message: String,
        /// The server refused a signed call's timestamp: the device's clock is
        /// off, and the wallet may well be fine.
        #[serde(rename = "clockSkew", skip_serializing_if = "Option::is_none")]
        clock_skew: Option<ClockSkew>,
        /// The engine's definitive verdict: no redial and no other exit helps.
        #[serde(rename = "fatalCause", skip_serializing_if = "Option::is_none")]
        fatal_cause: Option<WireFatalCause>,
    },
}

/// A clock refusal, as the Dart `WarrenClockSkewError` reads it.
#[derive(Debug, Serialize)]
pub struct ClockSkew {
    /// The server's clock minus this device's, in seconds (positive when the
    /// device is behind); `null` when the refusal carried no usable `Date`.
    #[serde(rename = "offsetSecs")]
    pub offset_secs: Option<i64>,
}

/// The engine's fatal cause, spelled as the Dart `WarrenFatalCause` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WireFatalCause {
    NotAuthorized,
    DeviceLimit,
    Banned,
    PolicyRefused,
    NoReachableEntry,
    /// Two different exits refused this device's time: the device clock is
    /// wrong, and the user sets the date and time to automatic.
    ClockSkew,
    /// The exits refuse the seal suite this build offers (their seal floor
    /// is above it): only an update reaches them.
    UpdateRequired,
    /// This install's device was revoked from another device of the account.
    /// Not an engine `FatalCause`: the daemon reads it from the engine's
    /// device registry state.
    DeviceRevoked,
}

impl From<FatalCause> for WireFatalCause {
    fn from(cause: FatalCause) -> Self {
        match cause {
            FatalCause::NotAuthorized => WireFatalCause::NotAuthorized,
            FatalCause::DeviceLimit => WireFatalCause::DeviceLimit,
            FatalCause::Banned => WireFatalCause::Banned,
            FatalCause::PolicyRefused => WireFatalCause::PolicyRefused,
            FatalCause::NoReachableEntry => WireFatalCause::NoReachableEntry,
            FatalCause::ClockSkew => WireFatalCause::ClockSkew,
            FatalCause::UpdateRequired => WireFatalCause::UpdateRequired,
            // `FatalCause` is `#[non_exhaustive]`: a cause this daemon does not
            // name yet still crosses as a definitive refusal, never as a
            // retryable failure.
            _ => WireFatalCause::PolicyRefused,
        }
    }
}

/// The connection state, serialized with the same names the Dart enum uses.
///
/// This is the full wire vocabulary shared with the Dart side, mirroring the
/// engine's `ConnectionState` lineage plus `Disconnected`. The current
/// (non-supervised) daemon only emits a subset (`Connected` / `Draining` /
/// `Disconnected`, plus errors); the others exist for protocol parity and a
/// future supervised daemon.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum ConnState {
    Connecting,
    Connected,
    Reconnecting,
    /// The session is being wound down while the killswitch still holds: sent
    /// when an explicit disconnect starts tearing the datapath down (and, once
    /// the daemon is supervised, when the exit signals a drain migration).
    /// Not final: `Disconnected` follows only after the network is restored.
    Draining,
    Failed,
    Disconnected,
}

impl Event {
    /// Builds a state event.
    pub fn state(state: ConnState) -> Self {
        Event::State { state }
    }

    /// Builds a redacted error event.
    pub fn error(kind: &str, message: impl Into<String>) -> Self {
        Event::Error {
            kind: kind.to_owned(),
            message: message.into(),
            clock_skew: None,
            fatal_cause: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_dart_request_shapes() {
        let configure: Request = serde_json::from_str(
            r#"{"type":"configure","mnemonic":"m","apiBase":"https://a","serverPubkeyPin":"p"}"#,
        )
        .expect("configure");
        // Omitted optional fields default: no root pin, DAITA off, IPv6 on,
        // lockdown off.
        assert!(matches!(
            configure,
            Request::Configure {
                multihop_root_pin: None,
                daita: false,
                request_ipv6: true,
                lockdown: false,
                ..
            }
        ));

        let connect: Request = serde_json::from_str(
            r#"{"type":"connect","exitPubkeyHex":"ab12","dnsOverTunnel":false}"#,
        )
        .expect("connect");
        match connect {
            Request::Connect {
                exit_pubkey_hex,
                dns_over_tunnel,
            } => {
                assert_eq!(exit_pubkey_hex, "ab12");
                assert!(!dns_over_tunnel);
            }
            _ => panic!("expected connect"),
        }

        let disconnect: Request = serde_json::from_str(r#"{"type":"disconnect"}"#).expect("disc");
        assert!(matches!(disconnect, Request::Disconnect));
    }

    #[test]
    fn configure_carries_daita_and_ipv6_options() {
        let configure: Request = serde_json::from_str(
            r#"{"type":"configure","mnemonic":"m","apiBase":"https://a",
                "serverPubkeyPin":"p","daita":true,"daitaMachine":"tamaraw",
                "requestIpv6":false}"#,
        )
        .expect("configure");
        match configure {
            Request::Configure {
                daita,
                daita_machine,
                request_ipv6,
                ..
            } => {
                assert!(daita);
                assert_eq!(daita_machine.as_deref(), Some("tamaraw"));
                assert!(!request_ipv6);
            }
            _ => panic!("expected configure"),
        }
    }

    #[test]
    fn configure_carries_lockdown() {
        let configure: Request = serde_json::from_str(
            r#"{"type":"configure","mnemonic":"m","apiBase":"https://a",
                "serverPubkeyPin":"p","lockdown":true}"#,
        )
        .expect("configure");
        assert!(matches!(
            configure,
            Request::Configure { lockdown: true, .. }
        ));
    }

    #[test]
    fn connect_defaults_dns_over_tunnel_on() {
        let connect: Request =
            serde_json::from_str(r#"{"type":"connect","exitPubkeyHex":"ab"}"#).expect("connect");
        assert!(matches!(
            connect,
            Request::Connect {
                dns_over_tunnel: true,
                ..
            }
        ));
    }

    #[test]
    fn configure_carries_the_device_to_register() {
        let configure: Request = serde_json::from_str(
            r#"{"type":"configure","mnemonic":"m","apiBase":"https://a",
                "serverPubkeyPin":"p","appVersion":"1.2.0",
                "deviceId":"CQkJCQkJCQkJCQkJCQkJCQ","deviceName":"quiet otter"}"#,
        )
        .expect("configure");
        match configure {
            Request::Configure {
                app_version,
                device_id,
                device_name,
                ..
            } => {
                assert_eq!(app_version.as_deref(), Some("1.2.0"));
                assert_eq!(device_id.as_deref(), Some("CQkJCQkJCQkJCQkJCQkJCQ"));
                assert_eq!(device_name.as_deref(), Some("quiet otter"));
            }
            _ => panic!("expected configure"),
        }
    }

    #[test]
    fn a_configure_request_never_prints_its_device() {
        let configure: Request = serde_json::from_str(
            r#"{"type":"configure","mnemonic":"m","apiBase":"https://a",
                "serverPubkeyPin":"p","appVersion":"1.2.0",
                "deviceId":"CQkJCQkJCQkJCQkJCQkJCQ","deviceName":"quiet otter"}"#,
        )
        .expect("configure");

        let rendered = format!("{configure:?}");

        assert!(!rendered.contains("CQkJ"), "{rendered}");
        assert!(!rendered.contains("otter"), "{rendered}");
    }

    #[test]
    fn a_revoked_device_crosses_under_its_own_name() {
        let cause = serde_json::to_value(WireFatalCause::DeviceRevoked).expect("cause json");

        assert_eq!(cause, "deviceRevoked");
    }

    #[test]
    fn a_configure_request_never_prints_its_mnemonic() {
        let configure: Request = serde_json::from_str(
            r#"{"type":"configure","mnemonic":"abandon ability able",
                "apiBase":"https://a","serverPubkeyPin":"p"}"#,
        )
        .expect("configure");

        let rendered = format!("{configure:?}");

        assert!(rendered.starts_with("Configure"), "{rendered}");
        assert!(!rendered.contains("abandon"), "{rendered}");
    }

    #[test]
    fn a_connect_request_never_prints_the_exit_key() {
        let connect: Request =
            serde_json::from_str(r#"{"type":"connect","exitPubkeyHex":"c0ffee00c0ffee00"}"#)
                .expect("connect");

        let rendered = format!("{connect:?}");

        assert!(rendered.starts_with("Connect"), "{rendered}");
        assert!(!rendered.contains("c0ffee"), "{rendered}");
    }

    #[test]
    fn serializes_events_as_the_dart_side_expects() {
        let state = serde_json::to_string(&Event::state(ConnState::Connected)).unwrap();
        assert_eq!(state, r#"{"type":"state","state":"connected"}"#);

        // The teardown-in-progress state (and, under a future supervised
        // daemon, the exit-drain migration): its spelling is shared with the
        // Dart enum and the TS WarrendState mirror.
        let draining = serde_json::to_string(&Event::state(ConnState::Draining)).unwrap();
        assert_eq!(draining, r#"{"type":"state","state":"draining"}"#);

        let error = serde_json::to_string(&Event::error("tunnel", "down")).unwrap();
        assert_eq!(
            error,
            r#"{"type":"error","kind":"tunnel","message":"down"}"#
        );
    }

    #[test]
    fn a_network_that_routes_no_entry_crosses_under_its_own_name() {
        let cause = serde_json::to_value(WireFatalCause::from(FatalCause::NoReachableEntry))
            .expect("cause json");

        assert_eq!(cause, "noReachableEntry");
    }

    #[test]
    fn a_device_clock_two_exits_refused_crosses_under_its_own_name() {
        let cause =
            serde_json::to_value(WireFatalCause::from(FatalCause::ClockSkew)).expect("cause json");

        assert_eq!(cause, "clockSkew");
    }

    /// The exits' seal floor above this build's seal is healed by an
    /// update, so it crosses under its own name, never as a policy refusal.
    #[test]
    fn a_seal_below_the_exits_floor_crosses_as_update_required() {
        let cause = serde_json::to_value(WireFatalCause::from(FatalCause::UpdateRequired))
            .expect("cause json");

        assert_eq!(cause, "updateRequired");
    }

    #[test]
    fn each_engine_fatal_cause_keeps_its_name_on_the_wire() {
        // The spellings are the Dart `WarrenFatalCause` names the client
        // parses back.
        for (cause, name) in [
            (FatalCause::NotAuthorized, "notAuthorized"),
            (FatalCause::DeviceLimit, "deviceLimit"),
            (FatalCause::Banned, "banned"),
            (FatalCause::PolicyRefused, "policyRefused"),
        ] {
            let json = serde_json::to_value(WireFatalCause::from(cause)).expect("cause json");
            assert_eq!(json, name);
        }
    }
}

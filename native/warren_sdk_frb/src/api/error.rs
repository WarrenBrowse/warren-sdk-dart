//! The typed error crossing the bridge.
//!
//! flutter_rust_bridge mirrors these as a Dart enum plus a plain class, so
//! `warren_sdk_ffi` maps `kind` to the matching sealed `WarrenError` without
//! parsing strings and without pulling in a code-generated union (freezed).
//! Messages are already redacted by the engine (no key, address or IP).

use crate::api::datapath::{BanReasonDto, PinStateDto, WarrenFatalCauseDto};

/// Category of a redacted failure crossing the bridge.
pub enum WarrenErrorKind {
    /// The mnemonic, key or signing input was malformed.
    Identity,
    /// An account API call failed (network, auth, server).
    Api,
    /// Relay-list verification or exit selection failed.
    Discovery,
    /// The tunnel or datapath failed.
    Tunnel,
    /// A privileged-mode failure (daemon or extension unavailable).
    Privilege,
}

/// A categorized, redacted failure surfaced to Dart.
pub struct WarrenFfiError {
    /// The failure category, mapped to a sealed `WarrenError` subtype in Dart.
    pub kind: WarrenErrorKind,
    /// A redacted, human-readable description. Safe to log and display.
    pub message: String,
    /// Present when the server refused the call because the account is
    /// banned. A refused voucher redemption leaves the voucher unredeemed.
    pub ban: Option<BanRefusalDto>,
    /// Present when the server refused a signed call's timestamp: this
    /// device's clock is off, and the wallet may well be fine.
    pub clock_skew: Option<ClockSkewDto>,
    /// Present when the account's device registry refused the call, or a
    /// device identifier argument was malformed (warren-core doc 115).
    pub device: Option<DeviceRefusalDto>,
    /// Present when a connect's first session was refused for good: the
    /// engine's cause, the one a session's `fatal_cause` reads. No redial
    /// helps; the user acts on the cause.
    pub fatal: Option<WarrenFatalCauseDto>,
    /// Present when a connect found no session within its bound: where the
    /// datapath stood then. `PinnedLocationUnavailable` says the signed exit
    /// list withdraws the pinned location (maintenance).
    pub pin_state: Option<PinStateDto>,
    /// Present when a `/v3` signed document was refused under the anchors
    /// the client follows. The client kept what it held and read no legacy
    /// route: a party able to spoil the `/v3` answer would otherwise choose
    /// the route the client reads.
    pub signed_document: Option<SignedDocumentRefusalDto>,
}

/// Why a `/v3` signed document (the exit list, an issuer directory, the
/// multi-hop directory) was refused, typed for Dart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignedDocumentRefusalDto {
    /// The route answered a document the followed anchors refuse (forged,
    /// another schema, a signature set they do not cover), still refused
    /// once the anchors followed their succession chain.
    Refused,
    /// The route answered `404` after this client verified a document from
    /// it. Once the API served `/v3`, only a party able to break the
    /// transport turns its answer into a `404`.
    Withdrawn,
}

/// A device registry refusal (warren-core doc 115), typed for Dart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceRefusalDto {
    /// This install's device was revoked from another device of the account:
    /// disconnect, forget the device identity, and ask for the recovery
    /// phrase again.
    Revoked,
    /// The account already holds as many devices as it may, so this install
    /// is not registered and is issued nothing until another device is
    /// revoked: open the device list.
    LimitReached,
    /// A device identifier argument is not 16 bytes of base64url without
    /// padding.
    InvalidId,
}

/// The server's ban refusal (403 `{"error":"banned"}`), typed for Dart.
pub struct BanRefusalDto {
    /// Why the account is banned.
    pub reason: BanReasonDto,
    /// When the ban lapses on its own, Unix seconds. Absent for a ban that
    /// does not lapse, and when the refusing endpoint does not say.
    pub lapses_at_unix_secs: Option<u64>,
}

/// The server's clock refusal (401 `{"error":"clock_skew"}`), typed for Dart.
pub struct ClockSkewDto {
    /// The server's clock minus this device's, in seconds (positive when the
    /// device is behind). Absent when the refusal carried no usable `Date`.
    pub offset_secs: Option<i64>,
}

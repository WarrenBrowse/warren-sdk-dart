//! Stateful engine client wrapper for the account API.
//!
//! Holds a live `warren-sdk` client behind an opaque handle and exposes the
//! account surface (subscription, voucher redemption, exit listing, the
//! account's devices). All
//! protocol logic stays in the audited engine; this is thin delegation plus
//! error categorization for the bridge.

use std::sync::{Arc, Mutex, PoisonError};

use warren_sdk::api::dto::RegisterAccountRequest;
use warren_sdk::api::{ClientError, DeviceId};
use warren_sdk::discovery::{Relay, VerifiedExit};
use warren_sdk::identity::WarrenIdentity;
use warren_sdk::net::ProxyConfig;
use warren_sdk::product::TrustAnchors;
use warren_sdk::{
    AnchorStore, Circuit, DefaultClient, FileAnchorStore, FileGenerationStore, FileServerKeyStore,
    FirstSessionError, InMemoryAnchorStore, SdkError, WarrenClient, WarrenClientBuilder,
};
use zeroize::Zeroize;

use crate::api::datapath::{
    ban_reason_dto, fatal_to_dto, pin_state_dto, WarrenFatalCauseDto, WarrenSessionFrb,
};
use crate::api::device::{device_list_to_dto, device_platform_for, DeviceListDto};
use crate::api::error::{
    BanRefusalDto, ClockSkewDto, DeviceRefusalDto, SignedDocumentRefusalDto, WarrenErrorKind,
    WarrenFfiError,
};

/// The file in the client's state directory that keeps this install's device
/// identity, the name the engine's own FFI uses, so an app moving between the
/// two bindings keeps one device.
const DEVICE_FILE: &str = "device";

/// The file in the client's state directory that keeps the succession
/// statements its anchors were followed along, with the `/v3` routes it
/// verified a document from beside it (`anchors.v3-seen`): the name
/// warren-bolthole gives the same store.
const ANCHORS_FILE: &str = "anchors";

fn err(kind: WarrenErrorKind, message: impl Into<String>) -> WarrenFfiError {
    WarrenFfiError {
        kind,
        message: message.into(),
        ban: None,
        clock_skew: None,
        device: None,
        fatal: None,
        pin_state: None,
        signed_document: None,
    }
}

fn device_refusal(refusal: DeviceRefusalDto, message: &str) -> WarrenFfiError {
    WarrenFfiError {
        device: Some(refusal),
        ..err(WarrenErrorKind::Api, message)
    }
}

fn parse_device_id(id: String) -> Result<DeviceId, WarrenFfiError> {
    DeviceId::try_from(id)
        .map_err(|_| device_refusal(DeviceRefusalDto::InvalidId, "invalid device id"))
}

/// An exit advertised by the verified signed relay list. Only fields the relay
/// list actually carries are surfaced; port-forwarding is negotiated per
/// connection (not known at listing time).
pub struct ExitInfoDto {
    /// Stable, operator-assigned exit identifier (survives key rotation).
    pub id: String,
    /// ISO country code.
    pub country: String,
    /// City name.
    pub city: String,
    /// Whether the exit attests IPv6 egress.
    pub supports_ipv6: bool,
    /// The exit's X.509 cover domain (ADR-0004 mimicry), when it advertises one.
    /// Such exits require cover-cert dialing the engine does not do yet, so an app
    /// can use this to pre-filter exits it cannot reach.
    pub cover_domain: Option<String>,
    /// Relative selection weight the relay list advertises for load balancing.
    pub weight: u64,
    /// Whether the relay list marks the exit currently active.
    pub is_active: bool,
}

/// The account server's view of the caller's connection, from a signed
/// `GET /v1/check`. Lets an app confirm against the backend whether its traffic
/// egresses from a registered Warren exit, and where.
pub struct TunnelCheckDto {
    /// The public IP the account server observed for this call.
    pub ip: String,
    /// True when `ip` is a registered Warren exit (traffic is tunneled).
    pub is_exit: bool,
    /// Exit country (ISO 3166-1 alpha-2), when `is_exit`.
    pub country: Option<String>,
    /// Exit city, when known.
    pub city: Option<String>,
}

/// An opaque, live engine client bound to one identity and account API.
pub struct WarrenClientFrb {
    inner: Arc<DefaultClient>,
    address: String,
    /// The name this install's device registers under, as this client last
    /// knew it. A system-VPN daemon registering the same device takes it
    /// from here; the registry keeps the name of a device it already holds.
    device_name: Mutex<Option<String>>,
}

impl WarrenClientFrb {
    /// Builds a client from a mnemonic and the account API configuration.
    ///
    /// The mnemonic is consumed here and not retained; the engine zeroizes the
    /// derived signing key on drop.
    ///
    /// With an `app_version`, the client registers this install as a device
    /// of the account (warren-core doc 115) on the platform this build runs
    /// on, keeping the device identity in `state_dir`, which it then needs.
    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        mnemonic: String,
        api_base: String,
        api_alternative_hosts: Vec<String>,
        server_pubkey_pin: String,
        multihop_root_pin: Option<String>,
        daita: bool,
        daita_machine: Option<String>,
        request_ipv6: bool,
        state_dir: Option<String>,
        app_version: Option<String>,
    ) -> Result<WarrenClientFrb, WarrenFfiError> {
        let mut mnemonic = mnemonic;
        let identity_result = WarrenIdentity::from_mnemonic(&mnemonic);
        // The engine keeps only the zeroized derived key; wipe the bridge-side
        // copy immediately, on the error path too.
        mnemonic.zeroize();
        let identity =
            identity_result.map_err(|_| err(WarrenErrorKind::Identity, "invalid mnemonic"))?;
        let address = identity.address();
        // The pins as given, and the `/v3` anchors of the one environment
        // they name, the SDK's rule for a client that pins its keys itself.
        let anchors = TrustAnchors::from_pins(&[server_pubkey_pin], multihop_root_pin.as_slice());

        let mut builder = bridge_admission(WarrenClient::builder())
            .identity(identity)
            .api_base(api_base)
            .trust_anchors(&anchors);
        if !api_alternative_hosts.is_empty() {
            // Anti-censorship fallback: the engine tries these hosts (and a no-SNI
            // retry transport) when the primary API base is blocked.
            builder = builder.api_alternative_hosts(api_alternative_hosts);
        }
        if daita {
            builder = builder.daita();
            if let Some(machine) = daita_machine {
                builder = builder.daita_machine(machine);
            }
        }
        if request_ipv6 {
            builder = builder.request_ipv6();
        }
        let state_dir = state_dir.map(std::path::PathBuf::from);
        if let Some(dir) = state_dir.as_deref() {
            builder = keep_state(builder, dir)?;
        }
        builder = builder.anchor_store(anchor_store(state_dir.as_deref())?);
        let mut device_name = None;
        if let Some(app_version) = app_version {
            let dir = state_dir.as_deref().ok_or_else(|| {
                err(
                    WarrenErrorKind::Api,
                    "a device needs a state directory to keep its identity",
                )
            })?;
            let platform = device_platform_for(std::env::consts::OS).ok_or_else(|| {
                err(
                    WarrenErrorKind::Api,
                    "this platform cannot register a device",
                )
            })?;
            let path = dir.join(DEVICE_FILE);
            // The builder reads back the identity this call keeps, so both
            // see the same device.
            device_name = Some(warren_sdk::kept_device_identity(&path).name);
            builder = builder.device(path, platform, app_version);
        }
        let inner = builder
            .build()
            .map_err(|e| err(WarrenErrorKind::Api, e.to_string()))?;

        Ok(Self {
            inner: Arc::new(inner),
            address,
            device_name: Mutex::new(device_name),
        })
    }

    /// The SS58 `wb...` address of the bound identity.
    pub fn address(&self) -> String {
        self.address.clone()
    }

    /// Unix-seconds subscription expiry (`0` means no active subscription).
    pub async fn subscription_expiry(&self) -> Result<u64, WarrenFfiError> {
        let resp = self
            .inner
            .api()
            .subscription()
            .await
            .map_err(map_client_error)?;
        Ok(resp.expires_at)
    }

    /// Redeems a voucher and returns the new expiry (Unix seconds).
    pub async fn redeem_voucher(&self, secret: String) -> Result<u64, WarrenFfiError> {
        let req = RegisterAccountRequest {
            // The request DTO's pubkey is the validated `PubkeySs58` newtype;
            // `self.address` is already a valid SS58 string, so this cannot fail.
            pubkey_ss58: self
                .address
                .clone()
                .try_into()
                .map_err(|_| err(WarrenErrorKind::Identity, "invalid ss58 address"))?,
            // The DTO field turned optional (registering with no code lets the
            // server apply its campaign voucher); this path always carries one,
            // and `Some` keeps the wire form byte-identical.
            voucher_secret: Some(secret),
            referral_code: None,
        };
        let resp = self
            .inner
            .api()
            .redeem(&req)
            .await
            .map_err(map_client_error)?;
        Ok(resp.expires_at)
    }

    /// The account server's view of this connection (signed `GET /v1/check`):
    /// whether traffic egresses from a registered Warren exit, and which one.
    /// Confirms a tunnel end-to-end against the backend rather than a third-party
    /// IP echo.
    pub async fn check(&self) -> Result<TunnelCheckDto, WarrenFfiError> {
        let resp = self.inner.api().check().await.map_err(map_client_error)?;
        Ok(TunnelCheckDto {
            ip: resp.ip,
            is_exit: resp.is_exit,
            // The engine types the country as the `CountryCode` newtype; the
            // Dart-facing DTO keeps it a plain string.
            country: resp.exit_country.map(String::from),
            city: resp.exit_city,
        })
    }

    /// Fetches and verifies the signed relay list, returning the exits.
    pub async fn list_exits(&self) -> Result<Vec<ExitInfoDto>, WarrenFfiError> {
        let selector = self.inner.fetch_exits().await.map_err(map_sdk_error)?;
        Ok(selector.relays().iter().map(relay_to_dto).collect())
    }

    /// Opens a self-healing multihop proxy to the exit whose Ed25519 identity is
    /// `exit_pubkey_hex` (the `id` from [`list_exits`]), binding the local
    /// listeners. Proxy mode always uses multihop, which real exits require.
    ///
    /// When `failover_exit_pubkeys_hex` is non-empty the datapath runs over the
    /// prioritized list `[exit_pubkey_hex, ..failover]`: it sticks with the first
    /// exit that connects and only rotates to the next candidate when the current
    /// one fails to (re)establish, so one broken exit no longer wedges the session.
    ///
    /// Returns once the first session carries the listeners' clients, at
    /// most [`warren_sdk::FIRST_SESSION_WITHIN`] after the listeners are
    /// bound: a request sent then is carried. A refusal that no redial heals
    /// fails it at once with the engine's cause (`fatal`), and a bound that
    /// passes fails it with where the datapath stood (`pin_state`); either
    /// way the datapath is torn down. Failures after this returns surface as
    /// connection state on the session, not as an error here.
    ///
    /// With no failover list and a `pin_policy`, the exit is pinned through
    /// the signed exit list instead: every reconnect re-reads it, so an exit a
    /// rollout withdraws is never redialled, and the policy says whether the
    /// session waits for it ([`PinPolicyDto::Strict`]) or runs elsewhere
    /// meanwhile ([`PinPolicyDto::Prefer`]). The session's pin states say
    /// which.
    pub async fn connect_proxy(
        &self,
        exit_pubkey_hex: String,
        failover_exit_pubkeys_hex: Vec<String>,
        socks5_listen: String,
        http_listen: Option<String>,
        dns_server: Option<String>,
        pin_policy: Option<crate::api::datapath::PinPolicyDto>,
    ) -> Result<WarrenSessionFrb, WarrenFfiError> {
        let directory = self
            .inner
            .fetch_multihop_directory()
            .await
            .map_err(map_sdk_error)?;
        let resolve = |hex_id: &str| -> Result<VerifiedExit, WarrenFfiError> {
            let target: [u8; 32] = hex::decode(hex_id)
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| err(WarrenErrorKind::Discovery, "invalid exit id"))?;
            directory
                .iter()
                .find(|candidate| candidate.exit_ed25519_pubkey == target)
                .cloned()
                .ok_or_else(|| err(WarrenErrorKind::Discovery, "exit not in multihop directory"))
        };

        let primary = resolve(&exit_pubkey_hex)?;

        let cfg = ProxyConfig {
            socks5: socks5_listen
                .parse()
                .map_err(|_| err(WarrenErrorKind::Tunnel, "invalid socks5 listen address"))?,
            http: match http_listen {
                Some(addr) => Some(
                    addr.parse()
                        .map_err(|_| err(WarrenErrorKind::Tunnel, "invalid http listen address"))?,
                ),
                None => None,
            },
            // Optional resolver override (IPv4, port 53 implied) for exits that
            // disable the default tunnel DNS; otherwise the engine default.
            dns_server: match dns_server {
                Some(addr) => Some(
                    addr.parse::<std::net::Ipv4Addr>()
                        .map_err(|_| err(WarrenErrorKind::Tunnel, "invalid dns server address"))?,
                ),
                None => None,
            },
            // Fresh per session, read back through the session's credentials.
            credentials: None,
        };

        let handle = if let (true, Some(policy)) =
            (failover_exit_pubkeys_hex.is_empty(), pin_policy)
        {
            if primary.dns_disabled && cfg.dns_server.is_none() {
                return Err(map_sdk_error(warren_sdk::SdkError::ExitDnsDisabled));
            }
            let listeners = warren_sdk::ProxyListeners::bind(&cfg)
                .await
                .map_err(map_sdk_error)?;
            Arc::clone(&self.inner)
                .start_proxy_supervised_pinned(
                    warren_sdk::ExitPin::ExitKey(primary.exit_ed25519_pubkey),
                    crate::api::datapath::pin_policy(policy),
                    &listeners,
                    cfg.dns_server,
                )
                .await
                .map_err(map_sdk_error)?
        } else if failover_exit_pubkeys_hex.is_empty() {
            self.inner
                .start_proxy_supervised(&Circuit::SingleHop(primary), &cfg)
                .await
                .map_err(map_sdk_error)?
        } else {
            let mut candidates = Vec::with_capacity(1 + failover_exit_pubkeys_hex.len());
            candidates.push(primary);
            for hex_id in &failover_exit_pubkeys_hex {
                candidates.push(resolve(hex_id)?);
            }
            let circuits: Vec<Circuit> = candidates.into_iter().map(Circuit::SingleHop).collect();
            self.inner
                .start_proxy_supervised_failover(&circuits, &cfg)
                .await
                .map_err(map_sdk_error)?
        };
        // The handle answers once the listeners are bound, before any session:
        // wait for the first one, so a connect that returns can carry, and a
        // refused one says why. Dropping the handle on an error tears it down.
        handle
            .first_session(warren_sdk::FIRST_SESSION_WITHIN)
            .await
            .map_err(|error| connect_refusal(error, self.inner.device_revoked()))?;
        Ok(WarrenSessionFrb::new(handle))
    }

    /// This install's device identifier (base64url), when the client was
    /// built with an app version. Keep it out of every log.
    pub fn device_id(&self) -> Option<String> {
        self.inner.device_id().map(String::from)
    }

    /// The name this install's device registers under, as this client last
    /// knew it, when the client was built with an app version. A rename
    /// made from another device reaches it only through the next list.
    pub fn device_name(&self) -> Option<String> {
        self.device_name
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether this install's device was revoked from another device of the
    /// account, as the last credential refresh learned. Sticky. When it reads
    /// `true` the app disconnects, says "This device was disconnected from
    /// another device of your account", calls [`Self::forget_device`] and asks
    /// for the recovery phrase again.
    pub fn device_revoked(&self) -> bool {
        self.inner.device_revoked()
    }

    /// Whether the last credential refresh found the account's device cap
    /// reached: this install is not registered and is issued no session token
    /// until another device is revoked. Not sticky.
    pub fn device_limit_reached(&self) -> bool {
        self.inner.device_limit_reached()
    }

    /// The account's devices, this install's marked `this_device`, and the
    /// last day an older client of the account was superseded.
    pub async fn list_devices(&self) -> Result<DeviceListDto, WarrenFfiError> {
        self.inner
            .list_devices()
            .await
            .map(device_list_to_dto)
            .map_err(map_sdk_error)
    }

    /// Renames a device of the account. Renaming this install's own device
    /// also keeps the name for its later registrations.
    pub async fn rename_device(
        &self,
        device_id: String,
        name: String,
    ) -> Result<(), WarrenFfiError> {
        let id = parse_device_id(device_id)?;
        self.inner
            .rename_device(id, &name)
            .await
            .map_err(map_sdk_error)?;
        if self.inner.device_id() == Some(id) {
            *self
                .device_name
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(name);
        }
        Ok(())
    }

    /// Revokes a device of the account. Revoking this install's own device is
    /// a logout: the next refresh reads it revoked.
    pub async fn revoke_device(&self, device_id: String) -> Result<(), WarrenFfiError> {
        let id = parse_device_id(device_id)?;
        self.inner.revoke_device(id).await.map_err(map_sdk_error)
    }

    /// Erases this install's kept device identity from the state directory,
    /// once it was revoked or logged out: the next client draws a new one.
    /// Does nothing for a client without a device.
    pub fn forget_device(&self) -> Result<(), WarrenFfiError> {
        self.inner.forget_device().map_err(|_| {
            err(
                WarrenErrorKind::Api,
                "the device identity could not be erased",
            )
        })
    }

    /// Permanently deletes the account bound to this identity (signed
    /// `DELETE /v1/account`). App stores require an in-app account-deletion path.
    pub async fn delete_account(&self) -> Result<(), WarrenFfiError> {
        self.inner
            .api()
            .delete_account()
            .await
            .map_err(map_client_error)
    }
}

fn relay_to_dto(relay: &Relay) -> ExitInfoDto {
    ExitInfoDto {
        // The Ed25519 endpoint key is the canonical exit identity shared with
        // the multihop directory, so `connect` can cross-reference an exit the
        // app selected here against the directory entry it must dial.
        id: hex::encode(relay.endpoint_id()),
        country: relay.location().country_code().to_owned(),
        city: relay.location().city().to_owned(),
        supports_ipv6: relay.ipv6_egress(),
        cover_domain: relay.cover_domain().map(str::to_owned),
        weight: relay.weight(),
        is_active: relay.is_active(),
    }
}

fn map_client_error(error: ClientError) -> WarrenFfiError {
    let ban = match &error {
        ClientError::Banned {
            reason_code,
            lapses_at_unix_secs,
        } => Some(BanRefusalDto {
            reason: ban_reason_dto(reason_code),
            lapses_at_unix_secs: *lapses_at_unix_secs,
        }),
        _ => None,
    };
    let clock_skew = match &error {
        ClientError::ClockSkew { offset_secs } => Some(ClockSkewDto {
            offset_secs: *offset_secs,
        }),
        _ => None,
    };
    let device = match &error {
        ClientError::DeviceRevoked { .. } => Some(DeviceRefusalDto::Revoked),
        ClientError::DeviceLimitReached => Some(DeviceRefusalDto::LimitReached),
        _ => None,
    };
    // The API refusing this build's authentication for the account is the
    // same verdict as the exits refusing its seal: only an update ends it,
    // and the app already renders that cause.
    // An account that moved to another phrase is terminal: the SDK signs
    // nothing more for it.
    let fatal = match &error {
        ClientError::UpdateRequired => Some(WarrenFatalCauseDto::UpdateRequired),
        ClientError::AccountClosed => Some(WarrenFatalCauseDto::AccountClosed),
        _ => None,
    };
    // A refused `/v3` document is a verification verdict on what the API
    // served, as a bad relay-list signature is, never a failed call.
    let signed_document = match &error {
        ClientError::DocumentRefused { .. } => Some(SignedDocumentRefusalDto::Refused),
        ClientError::DocumentWithdrawn { .. } => Some(SignedDocumentRefusalDto::Withdrawn),
        _ => None,
    };
    let kind = match signed_document {
        Some(_) => WarrenErrorKind::Discovery,
        None => WarrenErrorKind::Api,
    };
    WarrenFfiError {
        ban,
        clock_skew,
        device,
        fatal,
        signed_document,
        ..err(kind, error.to_string())
    }
}

/// Keeps the client's state in `dir` across restarts: the anti-rollback
/// floors and the first-use server pin, so a downgraded relay or multi-hop
/// list or a swapped server key cannot slip past on the next launch, and the
/// token serial a restarted app leads with, so the exit hands back its inner
/// address and forwarded ports. Mirrors the engine FFI's `with_persistence`;
/// the filenames must match for state continuity.
fn keep_state(
    builder: WarrenClientBuilder,
    dir: &std::path::Path,
) -> Result<WarrenClientBuilder, WarrenFfiError> {
    let io_err = |_| {
        err(
            WarrenErrorKind::Api,
            "persistence state directory is not usable",
        )
    };
    std::fs::create_dir_all(dir).map_err(io_err)?;
    let relay_gen = FileGenerationStore::new(dir.join("relay_generation")).map_err(io_err)?;
    let mh_gen = FileGenerationStore::new(dir.join("multihop_generation")).map_err(io_err)?;
    let key_store = FileServerKeyStore::new(dir.join("server_key")).map_err(io_err)?;
    Ok(builder
        .generation_store(Arc::new(relay_gen))
        .multihop_generation_store(Arc::new(mh_gen))
        .server_key_store(Arc::new(key_store))
        .token_rotation(warren_sdk::kept_token_rotation(&dir.join("token_rotation"))))
}

/// The store the client keeps its anchors in: the file in `state_dir`, so a
/// restarted client verifies under the generation it reached and still
/// refuses a `404` on a `/v3` route it verified a document from. Without a
/// state directory the store is the process's memory. A marks file
/// (`anchors.v3-seen`) that is damaged, empty or cannot be read does not
/// refuse the client: the SDK's store heals it to every `/v3` document route
/// marked and rewrites it in that form, so a `404` on any document route is
/// refused from then on. The store's one `tracing` warning about it is not
/// collected here: this crate installs no subscriber. An anchor file that
/// exists and cannot be read, or a directory that takes no file, is refused
/// as the other state files are: started from memory instead, the client
/// would lose its marks and read a legacy route again on a `404`.
fn anchor_store(
    state_dir: Option<&std::path::Path>,
) -> Result<Arc<dyn AnchorStore>, WarrenFfiError> {
    Ok(match state_dir {
        Some(dir) => Arc::new(FileAnchorStore::new(dir.join(ANCHORS_FILE)).map_err(|_| {
            err(
                WarrenErrorKind::Api,
                "persistence state directory is not usable",
            )
        })?),
        None => Arc::new(InMemoryAnchorStore::default()),
    })
}

/// How every client of the bridge is admitted at an exit: by the wallet's
/// anonymous session tokens only. With no token to lead with, a session is
/// not set up, rather than sent as the wallet-signed request that names the
/// account to the exit it lands on.
fn bridge_admission(builder: WarrenClientBuilder) -> WarrenClientBuilder {
    builder.session_admission(warren_sdk::SessionAdmission::TokensOnly)
}

/// How a connect refused for the account's standing crosses the bridge: the
/// engine's cause, except a revoked device, which the engine reports as not
/// authorized and the client's device flag tells apart, so the app names it
/// rather than asking the user to renew a subscription that is active.
fn connect_refusal(error: FirstSessionError, device_revoked: bool) -> WarrenFfiError {
    let crossed = first_session_error(error);
    match crossed.fatal {
        Some(WarrenFatalCauseDto::NotAuthorized) if device_revoked => WarrenFfiError {
            fatal: Some(WarrenFatalCauseDto::DeviceRevoked),
            ..crossed
        },
        _ => crossed,
    }
}

/// How a connect whose first session did not come up crosses the bridge: a
/// refusal with the engine's cause, a bound that passed with where the
/// datapath stood.
fn first_session_error(error: FirstSessionError) -> WarrenFfiError {
    let base = err(WarrenErrorKind::Tunnel, error.to_string());
    match error {
        FirstSessionError::Refused(cause) => WarrenFfiError {
            fatal: Some(fatal_to_dto(cause)),
            ..base
        },
        FirstSessionError::NotWithin { pin, .. } => WarrenFfiError {
            pin_state: Some(pin_state_dto(pin)),
            ..base
        },
        // `#[non_exhaustive]`: a future outcome crosses untyped.
        _ => base,
    }
}

fn map_sdk_error(error: SdkError) -> WarrenFfiError {
    // An account API failure keeps the typed refusals (ban, clock) it carries.
    let error = match error {
        SdkError::Api(api) => return map_client_error(api),
        other => other,
    };
    let kind = match error {
        SdkError::Discovery(_)
        | SdkError::Selector(_)
        | SdkError::StaleRelayList
        | SdkError::RolledBackRelayList { .. } => WarrenErrorKind::Discovery,
        SdkError::Tunnel(_) | SdkError::Multihop(_) => WarrenErrorKind::Tunnel,
        _ => WarrenErrorKind::Api,
    };
    err(kind, error.to_string())
}

#[cfg(test)]
mod tests {
    use warren_sdk::api::{BanReasonCode, ClientError};
    use warren_sdk::SdkError;

    use super::{
        first_session_error, map_client_error, map_sdk_error, WarrenClientFrb, WarrenSessionFrb,
        DEVICE_FILE,
    };
    use crate::api::datapath::{BanReasonDto, PinStateDto, WarrenFatalCauseDto};
    use crate::api::error::{
        DeviceRefusalDto, SignedDocumentRefusalDto, WarrenErrorKind, WarrenFfiError,
    };
    use crate::api::identity::generate_mnemonic;

    async fn client(
        state_dir: Option<&std::path::Path>,
        app_version: Option<&str>,
    ) -> Result<WarrenClientFrb, WarrenFfiError> {
        WarrenClientFrb::create(
            generate_mnemonic(),
            "https://api.example.test".to_owned(),
            Vec::new(),
            "00".repeat(32),
            None,
            false,
            None,
            false,
            state_dir.map(|d| d.to_string_lossy().into_owned()),
            app_version.map(str::to_owned),
        )
        .await
    }

    /// The bridge never names the wallet to an exit: with no token to lead
    /// with, its client sets up no session rather than sending the
    /// wallet-signed request.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bridge_client_with_no_token_sends_no_setup_naming_the_wallet() {
        let exit_key = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let (addr, keys, seen) = warren_test_support::spawn_token_multihop_exit(exit_key).await;
        let exit = warren_sdk::discovery::VerifiedExit {
            exit_id: keys.exit_id,
            exit_ed25519_pubkey: keys.ed25519_pubkey,
            exit_x25519_multihop_pubkey: keys.x25519_pubkey,
            endpoint: addr,
            endpoint_v6: None,
            country: "ZZ".to_owned(),
            asn: 0,
            city: "Test".to_owned(),
            weight: 100,
            dns_disabled: false,
            cover_domain: None,
            tcp_fallback: false,
            edge_cert_sha256: None,
            exit_mlkem768_pubkey: None,
        };
        // An issuer that publishes no epoch: the wallet holds no token.
        let client = super::bridge_admission(
            warren_sdk::WarrenClient::builder()
                .min_suite(warren_sdk::KemSuite::Dhkem)
                .identity(warren_sdk::identity::WarrenIdentity::from_seed(&[0x7c; 32]))
                .api_base("https://api.example.test")
                .allow_any_server_key(),
        )
        .build_with_transport(warren_test_support::issuer::FakeEntitlementIssuer::new(
            &[],
            3,
        ))
        .expect("build");

        let dialed = client.connect_multihop(&exit).await;

        assert!(dialed.is_err(), "no token, no session");
        assert!(
            !seen
                .seen()
                .iter()
                .any(|s| matches!(s, warren_test_support::SeenSetup::Wallet { .. })),
            "the exit saw a setup request naming the wallet"
        );
    }

    /// A connect the exit refused for good carries the engine's cause, so the
    /// app names it instead of reporting a tunnel that never came up.
    #[test]
    fn a_refused_first_session_crosses_with_its_fatal_cause() {
        let error = first_session_error(warren_sdk::FirstSessionError::Refused(
            warren_sdk::transport::FatalCause::NotAuthorized,
        ));

        assert!(matches!(error.kind, WarrenErrorKind::Tunnel));
        assert_eq!(error.fatal, Some(WarrenFatalCauseDto::NotAuthorized));
        assert_eq!(error.pin_state, None);
    }

    /// A pinned location in maintenance is told apart from an exit that
    /// does not answer.
    #[test]
    fn a_first_session_not_within_its_bound_crosses_with_the_pin_state() {
        let error = first_session_error(warren_sdk::FirstSessionError::NotWithin {
            within: std::time::Duration::from_secs(30),
            pin: warren_sdk::PinState::PinnedLocationUnavailable,
        });

        assert!(matches!(error.kind, WarrenErrorKind::Tunnel));
        assert_eq!(error.fatal, None);
        assert_eq!(
            error.pin_state,
            Some(PinStateDto::PinnedLocationUnavailable)
        );
        assert!(error.message.contains("30 s"), "{}", error.message);
    }

    #[test]
    fn a_datapath_that_stopped_before_its_first_session_crosses_untyped() {
        let error = first_session_error(warren_sdk::FirstSessionError::Stopped);

        assert!(matches!(error.kind, WarrenErrorKind::Tunnel));
        assert_eq!(error.fatal, None);
        assert_eq!(error.pin_state, None);
    }

    /// A bridge client of the wallet `seed` registered as a device at `path`,
    /// on the fake issuer and the bridge's own admission.
    fn device_client(
        seed: u8,
        issuer: warren_test_support::issuer::FakeEntitlementIssuer,
        path: &std::path::Path,
    ) -> warren_sdk::WarrenClient<warren_test_support::issuer::FakeEntitlementIssuer> {
        super::bridge_admission(
            warren_sdk::WarrenClient::builder()
                .min_suite(warren_sdk::KemSuite::Dhkem)
                .identity(warren_sdk::identity::WarrenIdentity::from_seed(&[seed; 32]))
                .api_base("https://api.example.test")
                .allow_any_server_key()
                .device(path, warren_sdk::api::DevicePlatform::Linux, "1.0.0"),
        )
        .build_with_transport(issuer)
        .expect("build")
    }

    /// An issuer minting tokens for the current epoch and the next.
    fn minting() -> warren_test_support::issuer::FakeEntitlementIssuer {
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after 1970")
            .as_secs()
            / warren_test_support::issuer::EPOCH_SECS;
        warren_test_support::issuer::FakeEntitlementIssuer::new(&[epoch, epoch + 1], 3)
    }

    /// A token exit of its own for the test keyed `seed`.
    async fn token_exit(seed: u8) -> (warren_sdk::Circuit, warren_test_support::TokenExit) {
        let exit_key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        let (addr, keys, seen) = warren_test_support::spawn_token_multihop_exit(exit_key).await;
        let exit = warren_sdk::discovery::VerifiedExit {
            exit_id: keys.exit_id,
            exit_ed25519_pubkey: keys.ed25519_pubkey,
            exit_x25519_multihop_pubkey: keys.x25519_pubkey,
            endpoint: addr,
            endpoint_v6: None,
            country: "ZZ".to_owned(),
            asn: 0,
            city: "Test".to_owned(),
            weight: 100,
            dns_disabled: false,
            cover_domain: None,
            tcp_fallback: false,
            edge_cert_sha256: None,
            exit_mlkem768_pubkey: None,
        };
        (warren_sdk::Circuit::SingleHop(exit), seen)
    }

    fn loopback_proxy() -> warren_sdk::net::ProxyConfig {
        warren_sdk::net::ProxyConfig {
            socks5: "127.0.0.1:0".parse().unwrap(),
            ..Default::default()
        }
    }

    /// Dart calls `disconnect` on a bridge worker thread, outside the runtime
    /// the session lives on, and an app may quit right after: the session
    /// must be ended at the exit by then. Left open, the exit keeps it and its
    /// token serial for its idle timeout, and five such ends within it read
    /// as the device limit (2026-12-05).
    #[test]
    fn a_disconnect_on_a_bridge_thread_ends_the_session_at_the_exit_before_the_app_goes() {
        let exit_runtime = tokio::runtime::Runtime::new().expect("exit runtime");
        let (circuit, seen) = exit_runtime.block_on(token_exit(0x31));
        let dir = std::env::temp_dir().join(format!("frb-disconnect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let client_runtime = tokio::runtime::Runtime::new().expect("client runtime");
        let session = client_runtime.block_on(async {
            let client = device_client(0x31, minting(), &dir.join("device"));
            let handle = client
                .start_proxy_supervised(&circuit, &loopback_proxy())
                .await
                .expect("the listeners bind");
            handle
                .first_session(std::time::Duration::from_secs(10))
                .await
                .expect("a session comes up");
            WarrenSessionFrb::new(handle)
        });
        assert_eq!(seen.open(), 1, "one session open at the exit");

        let started = std::time::Instant::now();
        std::thread::spawn(move || session.disconnect())
            .join()
            .expect("the bridge thread");
        let ended_in = started.elapsed();
        drop(client_runtime);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while seen.open() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            seen.open(),
            0,
            "the session must end with the disconnect, not at the exit's idle timeout"
        );
        assert!(
            ended_in < std::time::Duration::from_secs(1),
            "the disconnect held the caller for {ended_in:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// How the fake API answers for the account, as warren-api does.
    #[derive(Clone, Copy, Debug)]
    enum Standing {
        DeviceCap,
        Revoked,
        ClockSkew,
        Banned,
        Expired,
    }

    /// A connect refused for each standing of the account crosses the bridge
    /// at once with its own cause, before any setup reaches the exit.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_refusal_of_the_accounts_standing_crosses_under_its_own_name() {
        let cases = [
            (Standing::DeviceCap, WarrenFatalCauseDto::DeviceLimit),
            (Standing::Revoked, WarrenFatalCauseDto::DeviceRevoked),
            (Standing::ClockSkew, WarrenFatalCauseDto::ClockSkew),
            (Standing::Banned, WarrenFatalCauseDto::Banned),
            (Standing::Expired, WarrenFatalCauseDto::NotAuthorized),
        ];
        for (index, (standing, cause)) in cases.into_iter().enumerate() {
            let seed = 0x40 + u8::try_from(index).unwrap();
            let (circuit, seen) = token_exit(seed).await;
            let dir = std::env::temp_dir()
                .join(format!("frb-standing-{standing:?}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("device");
            let issuer = minting();
            match standing {
                Standing::DeviceCap => issuer.reach_device_limit(),
                Standing::Revoked => {
                    issuer.revoke_device(warren_sdk::kept_device_identity(&path).device_id);
                }
                Standing::ClockSkew => {
                    issuer.answer_issues_with(401, r#"{"error":"clock_skew","offset_secs":900}"#);
                }
                Standing::Banned => issuer.ban(),
                Standing::Expired => issuer.unsubscribe(),
            }
            let client = device_client(seed, issuer, &path);
            let started = std::time::Instant::now();
            let handle = client
                .start_proxy_supervised(&circuit, &loopback_proxy())
                .await
                .expect("the listeners bind");

            let refused = handle
                .first_session(std::time::Duration::from_secs(30))
                .await
                .map_err(|error| super::connect_refusal(error, client.device_revoked()))
                .err()
                .unwrap_or_else(|| panic!("{standing:?}: a session came up"));

            assert_eq!(refused.fatal, Some(cause), "{standing:?}");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(1),
                "{standing:?}: refused after {:?}",
                started.elapsed()
            );
            assert!(
                seen.seen().is_empty(),
                "{standing:?}: no setup reached the exit"
            );
            handle.shutdown();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Unwraps a bridge result; the bridge error has no `Debug` on purpose.
    fn ok<T>(result: Result<T, WarrenFfiError>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("unexpected bridge error: {}", error.message),
        }
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "warren-frb-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after the epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    #[tokio::test]
    async fn a_client_given_an_app_version_keeps_its_device_in_the_state_dir() {
        let dir = scratch_dir("kept");

        let first = ok(client(Some(&dir), Some("1.2.0")).await);
        let second = ok(client(Some(&dir), Some("1.2.0")).await);

        let id = first.device_id().expect("a registered install has an id");
        assert_eq!(second.device_id(), Some(id), "one install, one device");
        assert!(dir.join(DEVICE_FILE).exists());
        let kept = warren_sdk::kept_device_identity(&dir.join(DEVICE_FILE));
        assert_eq!(first.device_name(), Some(kept.name));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_client_without_an_app_version_registers_no_device() {
        let dir = scratch_dir("none");

        let plain = ok(client(Some(&dir), None).await);

        assert_eq!(plain.device_id(), None);
        assert_eq!(plain.device_name(), None);
        assert!(!dir.join(DEVICE_FILE).exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_device_without_a_state_directory_is_refused() {
        let refused = client(None, Some("1.2.0")).await;

        let Err(error) = refused else {
            panic!("a device without a state directory was accepted");
        };
        assert!(matches!(error.kind, WarrenErrorKind::Api));
        assert!(
            error.message.contains("state directory"),
            "{}",
            error.message
        );
    }

    #[tokio::test]
    async fn a_forgotten_device_is_drawn_anew_by_the_next_client() {
        let dir = scratch_dir("forget");
        let revoked = ok(client(Some(&dir), Some("1.2.0")).await);
        let old = revoked.device_id().expect("id");

        ok(revoked.forget_device());
        let next = ok(client(Some(&dir), Some("1.2.0")).await);

        assert_ne!(next.device_id().expect("id"), old);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_malformed_device_id_is_refused_typed_before_any_call() {
        let plain = ok(client(None, None).await);

        let renamed = plain
            .rename_device("not-a-device".to_owned(), "x".to_owned())
            .await;
        let revoked = plain.revoke_device("not-a-device".to_owned()).await;

        for result in [renamed, revoked] {
            let Err(error) = result else {
                panic!("a malformed device id was accepted");
            };
            assert_eq!(error.device, Some(DeviceRefusalDto::InvalidId));
        }
    }

    #[test]
    fn a_device_revocation_crosses_the_bridge_typed() {
        let mapped = map_sdk_error(SdkError::Api(ClientError::DeviceRevoked {
            revocation: None,
            revocation_v2: None,
        }));

        assert!(matches!(mapped.kind, WarrenErrorKind::Api));
        assert_eq!(mapped.device, Some(DeviceRefusalDto::Revoked));
        assert!(mapped.ban.is_none());
    }

    #[test]
    fn an_api_that_refuses_this_build_crosses_the_bridge_as_update_required() {
        let mapped = map_sdk_error(SdkError::Api(ClientError::UpdateRequired));

        assert!(matches!(mapped.kind, WarrenErrorKind::Api));
        assert!(matches!(
            mapped.fatal,
            Some(WarrenFatalCauseDto::UpdateRequired)
        ));
    }

    #[test]
    fn an_account_that_moved_crosses_the_bridge_as_account_closed() {
        let mapped = map_sdk_error(SdkError::Api(ClientError::AccountClosed));

        assert!(matches!(mapped.kind, WarrenErrorKind::Api));
        assert!(matches!(
            mapped.fatal,
            Some(WarrenFatalCauseDto::AccountClosed)
        ));
    }

    #[test]
    fn the_device_cap_crosses_the_bridge_typed() {
        let mapped = map_client_error(ClientError::DeviceLimitReached);

        assert_eq!(mapped.device, Some(DeviceRefusalDto::LimitReached));
    }

    #[test]
    fn a_ban_refusal_crosses_the_bridge_typed() {
        let mapped = map_client_error(ClientError::Banned {
            reason_code: BanReasonCode::PortForwardingAbuse,
            lapses_at_unix_secs: Some(1_790_336_000),
        });

        assert!(matches!(mapped.kind, WarrenErrorKind::Api));
        let ban = mapped.ban.expect("a ban refusal carries its ban");
        assert!(matches!(ban.reason, BanReasonDto::PortForwardingAbuse));
        assert_eq!(ban.lapses_at_unix_secs, Some(1_790_336_000));
    }

    #[test]
    fn a_ban_without_a_lapse_keeps_the_lapse_absent() {
        let mapped = map_client_error(ClientError::Banned {
            reason_code: BanReasonCode::PortForwardingAbuse,
            lapses_at_unix_secs: None,
        });

        let ban = mapped.ban.expect("a ban refusal carries its ban");
        assert_eq!(ban.lapses_at_unix_secs, None);
    }

    #[test]
    fn a_clock_refusal_crosses_the_bridge_typed_with_its_offset() {
        let mapped = map_client_error(ClientError::ClockSkew {
            offset_secs: Some(-3_600),
        });

        assert!(matches!(mapped.kind, WarrenErrorKind::Api));
        assert!(mapped.ban.is_none());
        let skew = mapped
            .clock_skew
            .expect("a clock refusal carries its clock skew");
        assert_eq!(skew.offset_secs, Some(-3_600));
    }

    #[test]
    fn a_clock_refusal_from_a_session_call_keeps_its_type() {
        let mapped = map_sdk_error(SdkError::Api(ClientError::ClockSkew { offset_secs: None }));

        assert!(matches!(mapped.kind, WarrenErrorKind::Api));
        let skew = mapped
            .clock_skew
            .expect("a clock refusal carries its clock skew");
        assert_eq!(skew.offset_secs, None);
    }

    #[test]
    fn a_withdrawn_v3_document_crosses_the_bridge_typed_as_discovery() {
        let mapped = map_sdk_error(SdkError::Api(ClientError::DocumentWithdrawn {
            route: "/v3/exits".to_owned(),
        }));

        assert!(matches!(mapped.kind, WarrenErrorKind::Discovery));
        assert_eq!(
            mapped.signed_document,
            Some(SignedDocumentRefusalDto::Withdrawn)
        );
        assert!(mapped.ban.is_none() && mapped.device.is_none() && mapped.fatal.is_none());
    }

    #[test]
    fn a_refused_v3_document_crosses_the_bridge_typed_as_discovery() {
        let mapped = map_client_error(ClientError::DocumentRefused {
            route: "/v3/exits".to_owned(),
            reason: "signature set not covered".into(),
        });

        assert!(matches!(mapped.kind, WarrenErrorKind::Discovery));
        assert_eq!(
            mapped.signed_document,
            Some(SignedDocumentRefusalDto::Refused)
        );
    }

    #[test]
    fn a_plain_403_carries_no_ban() {
        let mapped = map_client_error(ClientError::ServerStatus {
            status: 403,
            body: r#"{"error":"forbidden"}"#.to_owned(),
        });

        assert!(matches!(mapped.kind, WarrenErrorKind::Api));
        assert!(mapped.ban.is_none());
        assert!(mapped.clock_skew.is_none());
        assert!(mapped.device.is_none());
    }
}

/// A bridge client reads the signed documents from `/v3` under the anchors
/// of its channel, over the state it keeps: the anchor generation it reached
/// and the `/v3` routes it verified a document from outlive the process.
#[cfg(test)]
mod documents_v3_tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use warren_contract::product::{Anchor, AnchorSuccessionChain, Environment};
    use warren_contract::v3_read::FollowedAnchor;
    use warren_discovery_core::suite_types::{
        AnchorKey, HolderSeed, KeyClass, KeyPurpose, PolicyRow, SigAlg, SigPolicy, SigningKey,
        TrustAnchor,
    };
    use warren_discovery_core::{sign_relay_list_v3, RelayListV3};
    use warren_sdk::api::{
        ClientError, FollowedAnchors, HttpRequest, HttpResponse, HttpTransport, TransportError,
    };
    use warren_sdk::identity::WarrenIdentity;
    use warren_sdk::{AnchorStore, SdkError, WarrenClient};
    use warrenguard_suite::signature::{SignedSuccession, SuccessionStatement};

    use super::{anchor_store, bridge_admission, keep_state, WarrenClientFrb, ANCHORS_FILE};
    use crate::api::error::WarrenErrorKind;
    use crate::api::identity::generate_mnemonic;

    const BASE: &str = "https://api.example.test";
    const SUBJECT: &str = "warren/test/server";
    const SUCCESSION: &str = "/v3/anchors/server/succession";

    /// Answers each path from a table, `404` for any other, and records every
    /// path asked.
    #[derive(Clone, Default)]
    struct Routes {
        answers: Arc<Mutex<HashMap<String, (u16, String)>>>,
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl Routes {
        fn serve(&self, path: &str, status: u16, body: impl Into<String>) -> &Self {
            self.answers
                .lock()
                .unwrap()
                .insert(path.to_owned(), (status, body.into()));
            self
        }

        fn asked(&self, path: &str) -> bool {
            self.asked.lock().unwrap().iter().any(|p| p == path)
        }
    }

    impl HttpTransport for Routes {
        async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            let path = request
                .url
                .strip_prefix(BASE)
                .unwrap_or(&request.url)
                .to_owned();
            self.asked.lock().unwrap().push(path.clone());
            let (status, body) = self
                .answers
                .lock()
                .unwrap()
                .get(&path)
                .cloned()
                .unwrap_or((404, "not found".to_owned()));
            Ok(HttpResponse::new(status, body.into_bytes()))
        }
    }

    fn key(seed: u8) -> SigningKey {
        SigningKey::derive(
            &HolderSeed::from_bytes([seed; 32]),
            KeyClass::new("server").unwrap(),
            SigAlg::ANCHOR,
            KeyPurpose::Objects,
        )
        .unwrap()
    }

    fn row() -> PolicyRow {
        PolicyRow::new(
            SigPolicy::Hybrid,
            vec![SigAlg::ANCHOR],
            vec![SigAlg::ANCHOR],
            Vec::new(),
        )
        .unwrap()
    }

    fn signs_objects(key: &SigningKey) -> AnchorKey {
        AnchorKey {
            key: key.public_key().clone(),
            purpose: KeyPurpose::Objects,
        }
    }

    /// A server anchor at generation 1 under `key`. Its statements are held
    /// to the composite alone: a shipped succession row adds a hash-based
    /// key, far too slow to sign in a debug test, and the rule followed is
    /// the same.
    fn follower(key: &SigningKey) -> FollowedAnchor {
        FollowedAnchor::new(
            TrustAnchor::new(SUBJECT.as_bytes().to_vec(), 1, vec![signs_objects(key)]),
            row(),
            row(),
        )
    }

    /// The chain that moves the anchor from `signer` to `next`, generation 2.
    fn rotated(signer: &SigningKey, next: &SigningKey) -> String {
        let statement = SuccessionStatement {
            subject: SUBJECT.as_bytes().to_vec(),
            generation: 2,
            keys: vec![signs_objects(next)],
        };
        let signed = SignedSuccession::sign(&statement, &[(signer, [7; 32])]).unwrap();
        serde_json::to_string(&AnchorSuccessionChain {
            subject: SUBJECT.to_owned(),
            statements_hex: vec![hex::encode(signed.encode())],
        })
        .unwrap()
    }

    /// A fresh `/v3` relay list signed by `signer`.
    fn relay_list(signer: &SigningKey) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let list = RelayListV3 {
            nodes: Vec::new(),
            generation: 7,
            signed_at: now - 60,
            expires_at: now + 3600,
            evicted: Vec::new(),
            seal_rotations: Vec::new(),
        };
        serde_json::to_string(&sign_relay_list_v3(&list, &[signer]).unwrap()).unwrap()
    }

    /// A bridge client keeping its state in `dir`, built as the bridge builds
    /// one, following the test server anchor held at `held` where a release
    /// follows the anchors of its channel.
    fn client(routes: &Routes, dir: &std::path::Path, held: &SigningKey) -> WarrenClient<Routes> {
        let builder = bridge_admission(WarrenClient::builder())
            .identity(WarrenIdentity::from_seed(&[0x5a; 32]))
            .api_base(BASE);
        let Ok(builder) = keep_state(builder, dir) else {
            panic!("the state directory is usable");
        };
        let Ok(store) = anchor_store(Some(dir)) else {
            panic!("the anchor file is usable");
        };
        builder
            .followed_anchors(FollowedAnchors::new(follower(held), None, store))
            .build_with_transport(routes.clone())
            .expect("build")
    }

    fn state_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("scratch dir")
    }

    #[tokio::test]
    async fn a_v3_route_verified_before_a_restart_refuses_its_404_after_it() {
        let (dir, server) = (state_dir(), key(1));
        let routes = Routes::default();
        routes.serve("/v3/exits", 200, relay_list(&server));
        client(&routes, dir.path(), &server)
            .fetch_exits()
            .await
            .expect("the /v3 list");

        routes.serve("/v3/exits", 404, "not found");
        let restarted = client(&routes, dir.path(), &server).fetch_exits().await;

        assert!(
            matches!(
                restarted,
                Err(SdkError::Api(ClientError::DocumentWithdrawn { .. }))
            ),
            "{:?}",
            restarted.err()
        );
        assert!(!routes.asked("/v2/exits"), "the legacy route was read");
    }

    #[tokio::test]
    async fn the_anchor_generation_reached_is_kept_across_a_restart() {
        let (dir, first, next) = (state_dir(), key(1), key(2));
        let routes = Routes::default();
        routes.serve(SUCCESSION, 200, rotated(&first, &next)).serve(
            "/v3/exits",
            200,
            relay_list(&next),
        );
        client(&routes, dir.path(), &first)
            .fetch_exits()
            .await
            .expect("verified under generation 2");

        // The succession route no longer answers: only the kept chain can
        // carry the restarted client to the key that signs the list.
        routes.serve(SUCCESSION, 404, "not found");
        let restarted = client(&routes, dir.path(), &first);

        let anchors = restarted.api().followed_anchors().expect("followed");
        assert_eq!(anchors.generation(Anchor::ServerKey), Some(2));
        restarted
            .fetch_exits()
            .await
            .expect("verified under the kept generation");
        assert!(dir.path().join(ANCHORS_FILE).exists());
    }

    #[tokio::test]
    async fn a_bridge_client_created_over_its_state_directory_keeps_its_channels_marks() {
        let dir = state_dir();
        let scope = Environment::Beta
            .anchor_table(Anchor::ServerKey)
            .expect("beta")
            .subject();
        // A route a client created earlier over this directory verified a
        // document from.
        let mut seen = warren_sdk::api::V3Seen::new();
        seen.restore(&["/v3/exits"]);
        warren_sdk::FileAnchorStore::new(dir.path().join(ANCHORS_FILE))
            .expect("the anchor file")
            .store_seen(&scope, &seen);

        let created = WarrenClientFrb::create(
            generate_mnemonic(),
            BASE.to_owned(),
            Vec::new(),
            first(Environment::Beta.server_pubkeys_hex()).to_owned(),
            None,
            false,
            None,
            false,
            Some(dir.path().to_string_lossy().into_owned()),
            None,
        )
        .await;

        let Ok(client) = created else {
            panic!("a beta client builds");
        };
        let anchors = client.inner.api().followed_anchors().expect("beta's");
        assert!(anchors.v3_seen().is_seen("/v3/exits"));
        assert!(
            !anchors.v3_seen().is_seen("/v3/tokens/keys"),
            "a healthy marks file healed to every route marked"
        );
    }

    #[tokio::test]
    async fn a_bridge_client_whose_anchor_file_cannot_be_read_is_refused() {
        let dir = state_dir();
        std::fs::create_dir(dir.path().join(ANCHORS_FILE)).unwrap();

        let refused = WarrenClientFrb::create(
            generate_mnemonic(),
            BASE.to_owned(),
            Vec::new(),
            first(Environment::Beta.server_pubkeys_hex()).to_owned(),
            None,
            false,
            None,
            false,
            Some(dir.path().to_string_lossy().into_owned()),
            None,
        )
        .await;

        let Err(error) = refused else {
            panic!("an unreadable anchor file was taken for no marks");
        };
        assert!(matches!(error.kind, WarrenErrorKind::Api));
        assert!(
            error.message.contains("state directory"),
            "{}",
            error.message
        );
    }

    /// The marks file of a store kept in `dir`.
    fn marks_file(dir: &std::path::Path) -> std::path::PathBuf {
        dir.join(format!("{ANCHORS_FILE}.v3-seen"))
    }

    /// Damages the marks file in `dir` as `how` names: bytes that are not
    /// JSON, JSON of another shape, no byte at all, or bytes this account
    /// cannot read (mode 0: as root, or off unix, they read, and the case is
    /// the unparsable one).
    fn damage_marks(dir: &std::path::Path, how: &str) {
        let marks = marks_file(dir);
        match how {
            "unparsable" => std::fs::write(&marks, "not the marks").unwrap(),
            "another shape" => std::fs::write(&marks, r#"{"beta":"/v3/exits"}"#).unwrap(),
            "zero-length" => std::fs::write(&marks, "").unwrap(),
            "unreadable" => {
                std::fs::write(&marks, "not the marks").unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&marks, std::fs::Permissions::from_mode(0o000))
                        .unwrap();
                }
            }
            other => panic!("no such damage: {other}"),
        }
    }

    const DAMAGES: [&str; 4] = ["unparsable", "another shape", "zero-length", "unreadable"];

    /// What a healed marks file holds: every route of every environment
    /// marked, the form the SDK's store writes.
    fn every_route_marked() -> serde_json::Value {
        serde_json::json!({ "all_routes_marked": true })
    }

    #[tokio::test]
    async fn a_bridge_client_created_over_a_damaged_marks_file_heals_to_every_route_marked() {
        for how in DAMAGES {
            let dir = state_dir();
            damage_marks(dir.path(), how);

            let created = WarrenClientFrb::create(
                generate_mnemonic(),
                BASE.to_owned(),
                Vec::new(),
                first(Environment::Beta.server_pubkeys_hex()).to_owned(),
                None,
                false,
                None,
                false,
                Some(dir.path().to_string_lossy().into_owned()),
                None,
            )
            .await;

            let client = match created {
                Ok(client) => client,
                Err(error) => panic!("{how}: the client was refused: {}", error.message),
            };
            let seen = client
                .inner
                .api()
                .followed_anchors()
                .expect("beta's")
                .v3_seen();
            for route in ["/v3/exits", "/v3/tokens/keys"] {
                assert!(seen.is_seen(route), "{how}: {route} is not marked");
            }
            assert!(
                !seen.is_seen(SUCCESSION),
                "{how}: a succession route was marked"
            );
            let rewritten: serde_json::Value =
                serde_json::from_slice(&std::fs::read(marks_file(dir.path())).unwrap())
                    .unwrap_or_else(|e| panic!("{how}: the healed file does not parse: {e}"));
            assert_eq!(rewritten, every_route_marked(), "{how}");
        }
    }

    #[tokio::test]
    async fn a_client_over_a_damaged_marks_file_refuses_a_later_404_on_a_v3_route() {
        let (dir, server) = (state_dir(), key(1));
        // The control: the same client with no marks file reads the legacy
        // route on that 404.
        let (fresh, unmarked) = (state_dir(), Routes::default());
        unmarked.serve("/v3/exits", 404, "not found");
        let _ = client(&unmarked, fresh.path(), &server).fetch_exits().await;
        assert!(
            unmarked.asked("/v2/exits"),
            "no fallback to measure against"
        );

        damage_marks(dir.path(), "unparsable");
        let routes = Routes::default();
        routes.serve("/v3/exits", 404, "not found");

        let fetched = client(&routes, dir.path(), &server).fetch_exits().await;

        assert!(
            matches!(
                fetched,
                Err(SdkError::Api(ClientError::DocumentWithdrawn { .. }))
            ),
            "{:?}",
            fetched.err()
        );
        assert!(!routes.asked("/v2/exits"), "the legacy route was read");
    }

    /// The first key of `table`, an environment the contract provisions.
    fn first(
        table: Result<&'static [&'static str], warren_sdk::product::UnprovisionedAnchor>,
    ) -> &'static str {
        table.expect("provisioned")[0]
    }

    /// The bridge reads its channel from its pins by the SDK's rule
    /// (`TrustAnchors::from_pins`, tested there): the anchors of the
    /// environment both pins name, none for a server key or a root of no
    /// environment.
    #[tokio::test]
    async fn a_bridge_client_follows_the_channel_its_pins_name() {
        let server = first(Environment::Beta.server_pubkeys_hex());
        let root = first(Environment::Beta.multihop_root_pubkeys_hex());
        let foreign = "ab".repeat(32);
        let follows = |pin: &str, root: Option<&str>| {
            let create = WarrenClientFrb::create(
                generate_mnemonic(),
                BASE.to_owned(),
                Vec::new(),
                pin.to_owned(),
                root.map(str::to_owned),
                false,
                None,
                false,
                None,
                None,
            );
            async move {
                let Ok(client) = create.await else {
                    panic!("the client builds");
                };
                client.inner.api().followed_anchors().is_some()
            }
        };

        assert!(follows(server, None).await, "the beta server key");
        assert!(follows(server, Some(root)).await, "and the beta root");
        assert!(!follows(&foreign, None).await, "a key of no environment");
        assert!(
            !follows(server, Some(&foreign)).await,
            "a stack whose root is overridden signs with no anchor of this build"
        );
    }
}

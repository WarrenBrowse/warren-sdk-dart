import 'package:meta/meta.dart';
import 'package:plugin_platform_interface/plugin_platform_interface.dart';

import 'connection_state.dart';
import 'devices.dart';
import 'errors.dart';
import 'models.dart';
import 'port_follow.dart';

/// Immutable configuration for creating an engine client.
///
/// The [mnemonic] is sensitive. A Dart `String` cannot be zeroized, so the SDK
/// never logs it and does not keep it longer than needed: the in-process engine
/// derives the signing key and zeroizes it in Rust, keeping only the public
/// address; the desktop daemon path holds it only until the client handle is
/// disposed, to reconfigure the privileged daemon per session. Obtain it from
/// the platform secure store, pass it here, and drop your own reference.
@immutable
class WarrenClientConfig {
  /// Creates a client configuration.
  const WarrenClientConfig({
    required this.mnemonic,
    required this.apiBase,
    required this.serverPubkeyPin,
    this.apiAlternativeHosts = const <String>[],
    this.multihopRootPin,
    this.daita = false,
    this.daitaMachine,
    this.requestIpv6 = true,
    this.lockdown = false,
    this.stateDir,
    this.appVersion,
  });

  /// The 12-word BIP39 mnemonic. Sensitive; see the class doc for its handling.
  final String mnemonic;

  /// The account API base, for example `https://api.warrenbrowse.com`.
  final Uri apiBase;

  /// Optional anti-censorship fallback hosts for the account API. When the
  /// primary [apiBase] is blocked, the engine retries against these hosts (and a
  /// no-SNI transport). Empty disables the fallback.
  final List<String> apiAlternativeHosts;

  /// The pinned server public key (hex) used to verify the signed relay list.
  ///
  /// When it, and [multihopRootPin] if given, are keys of an environment the
  /// engine ships anchors for, the client reads every signed document from
  /// its `/v3` route under that environment's composite anchors, and a
  /// legacy route only on a `404` from a `/v3` route it never verified a
  /// document from. A refused `/v3` document surfaces as a
  /// [WarrenDocumentRefusedError] or a [WarrenDocumentWithdrawnError].
  final String serverPubkeyPin;

  /// Optional pinned multihop directory root, for stricter PKI verification.
  final String? multihopRootPin;

  /// Whether to enable DAITA (Defense Against AI Traffic Analysis) padding.
  ///
  /// DAITA is configured when the client is built, so it is set here rather than
  /// per connection.
  final bool daita;

  /// An optional named DAITA machine from the curated pool; the engine picks a
  /// default when null. Ignored unless [daita] is true. The name is a public
  /// protocol label, not identity material.
  final String? daitaMachine;

  /// Whether to request a dual-stack IPv6 allocation from exits that serve it.
  ///
  /// On by default and always safe: an exit that serves no IPv6 simply grants
  /// none and the tunnel stays v4-only. When granted, IPv6 egress is routed
  /// through the tunnel.
  final bool requestIpv6;

  /// Lockdown mode: the kill switch keeps blocking the network on
  /// user-intended stops (disconnect, daemon stop) instead of restoring it.
  /// Served by privileged system-VPN implementations; proxy mode has no OS
  /// firewall to hold.
  final bool lockdown;

  /// Optional directory for on-disk persistence of the anti-rollback floors,
  /// the TOFU server pin, the anchor generation the client reached and the
  /// `/v3` routes it verified a document from (the in-process engine; the
  /// desktop daemon keeps its anchors and those marks in its own private
  /// state directory and ignores this one). Without it those live in memory
  /// only, so rollback protection and the refusal of a later `404` on a `/v3`
  /// route do not survive a restart. Pass a private, app-owned path.
  final String? stateDir;

  /// The embedding app's version (semver, at most 32 characters of
  /// `[0-9A-Za-z.+-]`). When set, the client registers this install as a
  /// device of the account (warren-core doc 115) on the platform it runs on,
  /// keeping the device identity in [stateDir], which it then requires. The
  /// account's device list shows it, and the account can revoke it.
  final String? appVersion;

  @override
  bool operator ==(Object other) =>
      other is WarrenClientConfig &&
      other.mnemonic == mnemonic &&
      other.apiBase == apiBase &&
      other.serverPubkeyPin == serverPubkeyPin &&
      _hostsEqual(other.apiAlternativeHosts, apiAlternativeHosts) &&
      other.multihopRootPin == multihopRootPin &&
      other.daita == daita &&
      other.daitaMachine == daitaMachine &&
      other.requestIpv6 == requestIpv6 &&
      other.lockdown == lockdown &&
      other.stateDir == stateDir &&
      other.appVersion == appVersion;

  @override
  int get hashCode => Object.hash(
        mnemonic,
        apiBase,
        serverPubkeyPin,
        Object.hashAll(apiAlternativeHosts),
        multihopRootPin,
        daita,
        daitaMachine,
        requestIpv6,
        lockdown,
        stateDir,
        appVersion,
      );

  static bool _hostsEqual(List<String> a, List<String> b) {
    if (a.length != b.length) return false;
    for (var i = 0; i < a.length; i++) {
      if (a[i] != b[i]) return false;
    }
    return true;
  }
}

/// The federated-plugin contract every platform implementation satisfies.
///
/// The facade package (`warren_sdk`) talks only to [instance]. The default
/// in-process implementation (`warren_sdk_ffi`, Mode A) registers itself;
/// privileged Mode B implementations override it per platform.
abstract class WarrenSdkPlatform extends PlatformInterface {
  /// Constructs a platform implementation. Subclasses must call this and pass
  /// the verification token through `super`.
  WarrenSdkPlatform() : super(token: _token);

  static final Object _token = Object();

  static WarrenSdkPlatform _instance = _UnsetWarrenSdkPlatform();

  /// The active platform implementation.
  static WarrenSdkPlatform get instance => _instance;

  /// Whether a real implementation has registered (versus the unset sentinel).
  static bool get hasInstance => _instance is! _UnsetWarrenSdkPlatform;

  /// Registers the active platform implementation. Implementations call this
  /// from their `registerWith`; the token guards against an unverified subclass.
  static set instance(WarrenSdkPlatform value) {
    PlatformInterface.verify(value, _token);
    _instance = value;
  }

  // --- Stateless identity helpers (no client needed) ---

  /// Generates a fresh BIP39 mnemonic, drawn by the engine at its length
  /// (24 words). A 12-word phrase from an older install still reads.
  Future<String> generateMnemonic();

  /// Derives the SS58 `wb...` address from a mnemonic.
  Future<String> addressFromMnemonic(String mnemonic);

  /// Encodes a 32-byte public key (hex) to its SS58 `wb...` address.
  Future<String> ss58Encode(String publicKeyHex);

  /// Decodes an SS58 `wb...` address back to its public key hex.
  Future<String> ss58Decode(String address);

  // --- Client lifecycle ---

  /// Creates an engine client bound to an identity and an account API.
  Future<WarrenClientHandle> createClient(WarrenClientConfig config);
}

/// An engine client handle. Wraps a live Rust client; the facade never exposes
/// it directly. Always [dispose] it when done.
abstract interface class WarrenClientHandle {
  /// The SS58 `wb...` address of the bound identity.
  String get address;

  /// Returns the current subscription snapshot.
  Future<SubscriptionInfo> subscription();

  /// Redeems a voucher secret, crediting the account. A banned account is
  /// refused with a [WarrenAccountBannedError] and the voucher stays unredeemed.
  Future<void> redeemVoucher(String secret);

  /// Permanently deletes the account bound to this identity. App stores require
  /// an in-app account-deletion path.
  Future<void> deleteAccount();

  /// Asks the account server what it observes for this connection: whether
  /// traffic egresses from a registered Warren exit, and which one.
  Future<TunnelCheck> checkTunnel();

  /// Fetches and verifies the signed relay list and returns the exits.
  Future<List<ExitInfo>> listExits();

  /// This install's device identifier, or `null` when the client was created
  /// without an app version and registers no device. Keep it out of logs.
  String? get deviceId;

  /// The name this install's device registers under, as this client last
  /// knew it, or `null` without a device. The account's list is the authority
  /// on the current name; this is what a first registration sends.
  Future<String?> deviceName();

  /// The account's devices, this install's marked.
  Future<WarrenDeviceList> listDevices();

  /// Renames the account's device [deviceId] to [name] (1 to 40 characters
  /// once trimmed, no control character). Throws a
  /// [WarrenInvalidDeviceIdError] for a malformed identifier.
  Future<void> renameDevice(String deviceId, String name);

  /// Revokes the account's device [deviceId]. Revoking this install's own
  /// device is a logout. Throws a [WarrenInvalidDeviceIdError] for a
  /// malformed identifier.
  Future<void> revokeDevice(String deviceId);

  /// Erases this install's kept device identity, once it was revoked or
  /// logged out: the next client draws a new one.
  Future<void> forgetDevice();

  /// Whether the last credential refresh found the account's device cap
  /// reached, so this install is issued nothing until another device is
  /// revoked. Not sticky.
  Future<bool> deviceLimitReached();

  /// Whether this install's device was revoked from another device of the
  /// account (broadcast, latest on listen). Sticky: once `true`, it stays.
  Stream<bool> get deviceRevoked;

  /// Opens a connection to [exit] using [mode] and [options].
  Future<WarrenSessionHandle> connect(
    ExitInfo exit,
    ConnectMode mode,
    ConnectOptions options,
  );

  /// Releases the client and any engine resources it holds.
  Future<void> dispose();
}

/// A live connection handle. Wraps a Rust session; the facade wraps it again as
/// a `WarrenSession`.
abstract interface class WarrenSessionHandle {
  /// The local proxy endpoints, in proxy mode; `null` in system-VPN mode.
  ProxyEndpoints? get endpoints;

  /// The live connection-state stream (broadcast, latest-state on listen).
  Stream<ConnectionState> get states;

  /// Where the session stands against its pinned exit (broadcast,
  /// latest-state on listen). A session that does not pin through the signed
  /// exit list (failover, system-VPN) stays [PinState.onPin].
  Stream<PinState> get pinStates;

  /// The maintenance-migration event stream (broadcast, latest event on
  /// listen; nothing is delivered before the first drain advisory). Richer
  /// than the bare [Draining] connection state: each [MigrationEvent] carries
  /// the drain deadline, the reason and the outcome, including a migration
  /// cancelled for a pinned-port conflict.
  Stream<MigrationEvent> get migrationEvents;

  /// Forwards an inbound tunnel-side [internalPort] to a local [localTarget]
  /// (`ip:port`) via NAT-PMP, re-mapped automatically across reconnects.
  ///
  /// [policy] controls how the external port follows the client across
  /// reconnects and maintenance migrations; [pinnedExternalPort] pins it for
  /// [PortFollowPolicy.keepPortOrStay] (`null` pins the first granted port).
  ///
  /// Proxy mode only, and only against an exit that runs a NAT-PMP gateway.
  /// Throws [WarrenUnsupportedError] in system-VPN mode.
  Future<WarrenForwardedPort> forwardPort(
    ForwardProtocol proto,
    int internalPort,
    String localTarget, {
    PortFollowPolicy policy = PortFollowPolicy.followBestEffort,
    int? pinnedExternalPort,
  });

  /// Tears the connection down.
  Future<void> disconnect();
}

/// An inbound forwarded port that re-maps itself across reconnects. Always
/// [dispose] it when done; the exit reclaims the port when the lease lapses.
abstract interface class WarrenForwardedPort {
  /// The local internal port being forwarded (stable for this handle's life).
  int get internalPort;

  /// The external port remote peers reach the app on, or `null` while the
  /// tunnel is down or before the first mapping is granted. Can change across
  /// reconnects, so do not cache it.
  Future<int?> externalPort();

  /// A broadcast stream of external-port changes (re-mappings), latest on
  /// listen.
  Stream<int?> get externalPorts;

  /// A broadcast stream of follow outcomes (latest on listen; nothing is
  /// delivered before the first establish attempt completes): what happened to
  /// this rule's external port on each (re)establish, so an app can surface
  /// "port re-mapped", "new auto port" or "conflict, port held".
  Stream<PortFollowOutcome> get outcomes;

  /// Tears the forward down.
  Future<void> dispose();
}

/// The default implementation, active until a real one registers. Every call
/// throws [WarrenUnsupportedError] with a clear remedy.
final class _UnsetWarrenSdkPlatform extends WarrenSdkPlatform {
  static const WarrenError _error = WarrenUnsupportedError(
    code: 'platform/unregistered',
    message: 'No Warren platform implementation is registered. Depend on '
        'warren_sdk (which bundles the in-process engine) or a Mode B platform '
        'package.',
  );

  @override
  Future<String> generateMnemonic() => throw _error;

  @override
  Future<String> addressFromMnemonic(String mnemonic) => throw _error;

  @override
  Future<String> ss58Encode(String publicKeyHex) => throw _error;

  @override
  Future<String> ss58Decode(String address) => throw _error;

  @override
  Future<WarrenClientHandle> createClient(WarrenClientConfig config) =>
      throw _error;
}

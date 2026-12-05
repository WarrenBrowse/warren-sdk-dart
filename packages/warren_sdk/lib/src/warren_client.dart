import 'package:warren_sdk_ffi/warren_sdk_ffi.dart';
import 'package:warren_sdk_platform_interface/warren_sdk_platform_interface.dart';

import 'warren_devices.dart';
import 'warren_session.dart';

/// The entry point of the Warren VPN SDK.
///
/// Create one with [WarrenClient.create], then query the account, list exits and
/// open connections. The client owns engine resources; call [dispose] when done.
///
/// The SDK works out of the box in proxy mode (no privilege) on every platform.
/// System-VPN mode is selected per connection and is served by the platform's
/// privileged implementation where available.
///
/// {@template warren_framework_agnostic}
/// This API is framework-agnostic: it exposes only `Future`s, broadcast
/// `Stream`s, immutable models and sealed errors, so it fits any app
/// architecture. For Riverpod integration, add the optional
/// `warren_sdk_riverpod` package.
/// {@endtemplate}
class WarrenClient {
  WarrenClient._(this._handle) : devices = WarrenDevices(_handle);

  final WarrenClientHandle _handle;

  /// The SS58 `wb...` address of the bound identity.
  String get address => _handle.address;

  /// The account's devices: list, rename and disconnect them, and learn when
  /// this install was disconnected from another device.
  final WarrenDevices devices;

  /// Creates a client bound to an identity and an account API.
  ///
  /// The [mnemonic] is consumed once and zeroized in the Rust engine; it is
  /// never retained in Dart. Read it from the platform secure store, pass it
  /// here, and drop your own reference.
  ///
  /// With an [appVersion] (the embedding app's semver), the client registers
  /// this install as a device of the account on the platform it runs on, so
  /// the account can list and disconnect it ([devices]); the device identity
  /// is kept in [stateDir], which it then requires.
  ///
  /// Throws a [WarrenIdentityError] if the mnemonic is invalid, or a
  /// [WarrenApiError] if the API base is unreachable during setup or an
  /// [appVersion] comes without a [stateDir].
  static Future<WarrenClient> create({
    required String mnemonic,
    required Uri apiBase,
    required String serverPubkeyPin,
    List<String> apiAlternativeHosts = const <String>[],
    String? multihopRootPin,
    bool daita = false,
    String? daitaMachine,
    bool requestIpv6 = true,
    bool lockdown = false,
    String? stateDir,
    String? appVersion,
  }) async {
    // Ensure the default in-process engine is registered. A privileged Mode B
    // implementation may have already overridden the instance; if so, this is a
    // no-op and that implementation is kept.
    WarrenSdkFfi.ensureRegistered();
    final handle = await WarrenSdkPlatform.instance.createClient(
      WarrenClientConfig(
        mnemonic: mnemonic,
        apiBase: apiBase,
        serverPubkeyPin: serverPubkeyPin,
        apiAlternativeHosts: apiAlternativeHosts,
        multihopRootPin: multihopRootPin,
        daita: daita,
        daitaMachine: daitaMachine,
        requestIpv6: requestIpv6,
        lockdown: lockdown,
        stateDir: stateDir,
        appVersion: appVersion,
      ),
    );
    return WarrenClient._(handle);
  }

  /// Returns the current subscription snapshot.
  ///
  /// Throws a [WarrenApiError] on a network or server failure.
  Future<SubscriptionInfo> subscription() => _handle.subscription();

  /// Redeems a voucher [secret], crediting the account.
  ///
  /// Throws a [WarrenApiError] if the voucher is invalid or already used, and
  /// a [WarrenAccountBannedError] when the account is banned: that refusal
  /// leaves the voucher unredeemed, so keep it to redeem once the ban ends.
  Future<void> redeemVoucher(String secret) => _handle.redeemVoucher(secret);

  /// Permanently deletes the account bound to this identity. App stores require
  /// an in-app account-deletion path.
  ///
  /// Throws a [WarrenApiError] on a network or server failure.
  Future<void> deleteAccount() => _handle.deleteAccount();

  /// Asks the account server what it observes for this connection: whether
  /// traffic egresses from a registered Warren exit, and which one. A
  /// backend-authoritative confirmation of the tunnel, independent of any
  /// third-party IP echo.
  ///
  /// Throws a [WarrenApiError] on a network or server failure.
  Future<TunnelCheck> checkTunnel() => _handle.checkTunnel();

  /// Fetches and verifies the signed relay list and returns the available
  /// exits.
  ///
  /// Throws a [WarrenDiscoveryError] if verification fails (bad signature,
  /// rollback or expiry).
  Future<List<ExitInfo>> listExits() => _handle.listExits();

  /// Selects the first exit from [exits] matching [query].
  ///
  /// This is a convenience filter (country, city, capability flags). The engine
  /// still performs weighted, wire-correct selection internally when building
  /// the circuit at [connect]. Returns `null` if nothing matches.
  static ExitInfo? selectExit(List<ExitInfo> exits, ExitQuery query) {
    for (final exit in exits) {
      if (query.country != null && exit.country != query.country) continue;
      if (query.city != null && exit.city != query.city) continue;
      if (query.requireIpv6 == true && !exit.supportsIpv6) continue;
      return exit;
    }
    return null;
  }

  /// Opens a connection to [exit].
  ///
  /// In [ConnectMode.proxy] (default) the engine runs in-process and the
  /// returned session exposes local proxy endpoints. It returns once the
  /// first session is up (within 30 seconds), so a request sent through the
  /// endpoints then is carried. In [ConnectMode.systemVpn] the privileged
  /// datapath captures all OS traffic.
  ///
  /// Throws a [WarrenConnectRefusedError] as soon as the exit refuses the
  /// session for good, with the [WarrenFatalCause] the user acts on; a
  /// [WarrenLocationUnavailableError] when the signed exit list withdraws the
  /// pinned location and the pin policy lets no other exit carry it; another
  /// [WarrenTunnelError] when no session came up within the bound or the
  /// handshake failed; a [WarrenPrivilegeError] if system-VPN mode is
  /// requested but the privileged component is unavailable. After a throw,
  /// nothing is left running. Failures after it returns arrive on the
  /// session's `states`.
  Future<WarrenSession> connect(
    ExitInfo exit, {
    ConnectMode mode = ConnectMode.proxy,
    ConnectOptions options = const ConnectOptions(),
  }) async {
    final session = await _handle.connect(exit, mode, options);
    return WarrenSession(session);
  }

  /// Releases the client and any engine resources it holds. After this, the
  /// client must not be used again.
  Future<void> dispose() => _handle.dispose();
}

import 'dart:async';
import 'dart:convert';

import 'package:flutter_test/flutter_test.dart';
import 'package:warren_sdk_desktop/warren_sdk_desktop.dart';
import 'package:warren_sdk_platform_interface/warren_sdk_platform_interface.dart';

void main() {
  const exit = ExitInfo(
    id: 'ab12',
    country: 'RO',
    city: 'Bucharest',
    supportsIpv6: true,
  );
  final config = WarrenClientConfig(
    mnemonic: 'donor sphere session favorite cry screen lesson gloom hollow '
        'regular wife link',
    apiBase: Uri.parse('https://api.example.test'),
    serverPubkeyPin: 'deadbeef',
    daita: true,
    daitaMachine: 'tamaraw',
    requestIpv6: false,
    lockdown: true,
  );

  group('createClient delegates to the inner platform and wraps the handle',
      () {
    test('control-plane calls and dispose forward to the inner handle',
        () async {
      final inner = _FakeInnerPlatform();
      final platform = DesktopWarrenSdkPlatform(
        inner: inner,
        daemonConnector: () async => throw StateError('not used'),
      );

      final handle = await platform.createClient(config);
      expect(handle.address, 'wbADDRESS');
      await handle.subscription();
      await handle.listExits();
      await handle.deleteAccount();
      await handle.dispose();

      final calls = inner.handle.calls;
      expect(
        calls,
        containsAll(['subscription', 'listExits', 'deleteAccount', 'dispose']),
      );
    });

    test('identity helpers forward to the inner platform', () async {
      final inner = _FakeInnerPlatform();
      final platform = DesktopWarrenSdkPlatform(
        inner: inner,
        daemonConnector: () async => throw StateError('not used'),
      );
      expect(await platform.generateMnemonic(), 'one two three');
      expect(await platform.addressFromMnemonic('m'), 'wbADDRESS');
    });
  });

  group('proxy mode stays in-process', () {
    test('a proxy connection delegates to the inner handle', () async {
      final inner = _FakeInnerPlatform();
      final platform = DesktopWarrenSdkPlatform(
        inner: inner,
        daemonConnector: () async => throw StateError('daemon not used'),
      );
      final handle = await platform.createClient(config);

      final session = await handle.connect(
        exit,
        ConnectMode.proxy,
        const ConnectOptions(),
      );

      expect(session.endpoints?.socks5, '127.0.0.1:51234');
      expect(inner.handle.calls, contains('connect:proxy'));
    });
  });

  group('system-VPN mode drives the daemon', () {
    test('configures the daemon, connects, and returns a TUN session',
        () async {
      final daemon = _FakeDaemon(
        reply: const StateEvent(DaemonConnectionState.connected),
      );
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => daemon.client,
      );
      final handle = await platform.createClient(config);

      final session = await handle.connect(
        exit,
        ConnectMode.systemVpn,
        const ConnectOptions(dnsOverTunnel: false),
      );

      // A system-VPN session captures everything: no local proxy endpoints.
      expect(session.endpoints, isNull);

      final received = daemon.received();
      final configure = received.whereType<ConfigureRequest>().single;
      expect(configure.mnemonic, config.mnemonic);
      expect(configure.serverPubkeyPin, 'deadbeef');
      // DAITA and IPv6 must reach the daemon, not be dropped at the boundary.
      expect(configure.daita, isTrue);
      expect(configure.daitaMachine, 'tamaraw');
      expect(configure.requestIpv6, isFalse);
      expect(configure.lockdown, isTrue);
      final connect = received.whereType<ConnectRequest>().single;
      expect(connect.exitPubkeyHex, 'ab12');
      expect(connect.dnsOverTunnel, isFalse);
    });

    test("the daemon registers the app's own device", () async {
      final daemon = _FakeDaemon(
        reply: const StateEvent(DaemonConnectionState.connected),
      );
      final inner = _FakeInnerPlatform()
        ..handle.deviceIdValue = 'CQkJCQkJCQkJCQkJCQkJCQ';
      final platform = DesktopWarrenSdkPlatform(
        inner: inner,
        daemonConnector: () async => daemon.client,
      );
      final handle = await platform.createClient(
        WarrenClientConfig(
          mnemonic: config.mnemonic,
          apiBase: config.apiBase,
          serverPubkeyPin: 'deadbeef',
          stateDir: '/tmp/warren-state',
          appVersion: '1.2.0',
        ),
      );

      await handle.connect(exit, ConnectMode.systemVpn, const ConnectOptions());

      final configure = daemon.received().whereType<ConfigureRequest>().single;
      expect(configure.appVersion, '1.2.0');
      expect(configure.deviceId, 'CQkJCQkJCQkJCQkJCQkJCQ');
      expect(configure.deviceName, 'quiet otter');
    });

    test('an app without a version sends the daemon no device', () async {
      final daemon = _FakeDaemon(
        reply: const StateEvent(DaemonConnectionState.connected),
      );
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => daemon.client,
      );
      final handle = await platform.createClient(config);

      await handle.connect(exit, ConnectMode.systemVpn, const ConnectOptions());

      final configure = daemon.received().whereType<ConfigureRequest>().single;
      expect(configure.appVersion, isNull);
      expect(configure.deviceId, isNull);
    });

    test('a revoked device fails the connect under its own code', () async {
      final daemon = _FakeDaemon(
        reply: const ErrorEvent(
          kind: 'api',
          message: 'revoked',
          fatalCause: WarrenFatalCause.deviceRevoked,
        ),
      );
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => daemon.client,
      );
      final handle = await platform.createClient(config);

      await expectLater(
        handle.connect(exit, ConnectMode.systemVpn, const ConnectOptions()),
        throwsA(
          isA<WarrenTunnelError>()
              .having((e) => e.code, 'code', 'tunnel/device-revoked'),
        ),
      );
    });

    test('device calls go to the in-process engine', () async {
      final inner = _FakeInnerPlatform()..handle.deviceIdValue = 'id';
      final platform = DesktopWarrenSdkPlatform(
        inner: inner,
        daemonConnector: () async => throw StateError('not used'),
      );
      final handle = await platform.createClient(config);

      expect(handle.deviceId, 'id');
      await handle.listDevices();
      await handle.renameDevice('id', 'loud heron');
      await handle.revokeDevice('id');
      await handle.forgetDevice();
      expect(await handle.deviceLimitReached(), isTrue);
      expect(await handle.deviceRevoked.first, isTrue);

      expect(
        inner.handle.calls,
        containsAll([
          'listDevices',
          'renameDevice:id:loud heron',
          'revokeDevice:id',
          'forgetDevice',
        ]),
      );
    });

    test('a daemon failure state throws a tunnel error and closes the daemon',
        () async {
      final daemon = _FakeDaemon(
        reply: const StateEvent(DaemonConnectionState.failed),
      );
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => daemon.client,
      );
      final handle = await platform.createClient(config);

      await expectLater(
        handle.connect(exit, ConnectMode.systemVpn, const ConnectOptions()),
        throwsA(isA<WarrenTunnelError>()),
      );
      expect(daemon.closed, isTrue);
    });

    test('a daemon error event surfaces as its typed error', () async {
      final daemon = _FakeDaemon(
        reply: const ErrorEvent(kind: 'privilege', message: 'denied'),
      );
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => daemon.client,
      );
      final handle = await platform.createClient(config);

      await expectLater(
        handle.connect(exit, ConnectMode.systemVpn, const ConnectOptions()),
        throwsA(isA<WarrenPrivilegeError>()),
      );
      expect(daemon.closed, isTrue);
    });

    test('a daemon clock refusal surfaces as a WarrenClockSkewError', () async {
      final daemon = _FakeDaemon(
        reply: const ErrorEvent(
          kind: 'api',
          message: 'clock',
          clockSkew: DaemonClockSkew(offsetSecs: 900),
        ),
      );
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => daemon.client,
      );
      final handle = await platform.createClient(config);

      await expectLater(
        handle.connect(exit, ConnectMode.systemVpn, const ConnectOptions()),
        throwsA(
          isA<WarrenClockSkewError>()
              .having((e) => e.offsetSecs, 'offsetSecs', 900),
        ),
      );
      expect(daemon.closed, isTrue);
    });

    test('a daemon fatal verdict throws a tunnel error named by its cause',
        () async {
      final daemon = _FakeDaemon(
        reply: const ErrorEvent(
          kind: 'tunnel',
          message: 'no entry',
          fatalCause: WarrenFatalCause.noReachableEntry,
        ),
      );
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => daemon.client,
      );
      final handle = await platform.createClient(config);

      await expectLater(
        handle.connect(exit, ConnectMode.systemVpn, const ConnectOptions()),
        throwsA(
          isA<WarrenTunnelError>()
              .having((e) => e.code, 'code', 'tunnel/no-reachable-entry'),
        ),
      );
      expect(daemon.closed, isTrue);
    });

    test('an unreachable daemon throws a privilege error', () async {
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async =>
            throw const SocketExceptionStub('no such file'),
      );
      final handle = await platform.createClient(config);

      await expectLater(
        handle.connect(exit, ConnectMode.systemVpn, const ConnectOptions()),
        throwsA(isA<WarrenPrivilegeError>()),
      );
    });

    test('an untrusted daemon socket surfaces its own privilege error',
        () async {
      // The connector refused a socket another account serves. That is a
      // different fix for the user than "install or start the daemon", so the
      // code must survive the handle unchanged.
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => throw const WarrenPrivilegeError(
          code: 'privilege/daemon-untrusted',
          message: 'untrusted',
        ),
      );
      final handle = await platform.createClient(config);

      await expectLater(
        handle.connect(exit, ConnectMode.systemVpn, const ConnectOptions()),
        throwsA(
          isA<WarrenPrivilegeError>().having(
            (e) => e.code,
            'code',
            'privilege/daemon-untrusted',
          ),
        ),
      );
    });

    test('the connection times out if the daemon never reports a state',
        () async {
      final daemon = _FakeDaemon(reply: null); // never replies
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => daemon.client,
        connectTimeout: const Duration(milliseconds: 50),
      );
      final handle = await platform.createClient(config);

      await expectLater(
        handle.connect(exit, ConnectMode.systemVpn, const ConnectOptions()),
        throwsA(isA<WarrenTunnelError>()),
      );
      expect(daemon.closed, isTrue);
    });

    test('disconnecting the session tells the daemon and closes it', () async {
      final daemon = _FakeDaemon(
        reply: const StateEvent(DaemonConnectionState.connected),
      );
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => daemon.client,
      );
      final handle = await platform.createClient(config);
      final session = await handle.connect(
        exit,
        ConnectMode.systemVpn,
        const ConnectOptions(),
      );

      await session.disconnect();

      expect(daemon.received().whereType<DisconnectRequest>(), isNotEmpty);
      expect(daemon.closed, isTrue);
    });

    test('disconnect waits for the terminal disconnected state', () async {
      // The daemon answers a disconnect with draining (teardown running, the
      // killswitch still holding) and only then disconnected (network
      // restored). disconnect() must complete on the terminal state, not
      // right after sending the request: a caller returning early would treat
      // a still-captured network as restored.
      final daemon = _FakeDaemon(
        reply: const StateEvent(DaemonConnectionState.connected),
      );
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => daemon.client,
      );
      final handle = await platform.createClient(config);
      final session = await handle.connect(
        exit,
        ConnectMode.systemVpn,
        const ConnectOptions(),
      );
      final seen = <ConnectionState>[];
      final sub = session.states.listen(seen.add);

      await session.disconnect();

      expect(
        seen,
        containsAllInOrder(const [Draining(), Disconnected()]),
        reason: 'disconnect() completed before the terminal disconnected state',
      );
      await sub.cancel();
    });

    test('forwardPort is not available on the system-VPN datapath', () async {
      final daemon = _FakeDaemon(
        reply: const StateEvent(DaemonConnectionState.connected),
      );
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => daemon.client,
      );
      final handle = await platform.createClient(config);
      final session = await handle.connect(
        exit,
        ConnectMode.systemVpn,
        const ConnectOptions(),
      );

      await expectLater(
        session.forwardPort(ForwardProtocol.tcp, 8080, '127.0.0.1:8080'),
        throwsA(
          isA<WarrenUnsupportedError>().having(
            (e) => e.code,
            'code',
            'forward/system-vpn-unavailable',
          ),
        ),
      );
    });

    test('a daemon that closes before connecting throws a privilege error',
        () async {
      final incoming = StreamController<List<int>>();
      // The socket closes as soon as we send: the state stream ends with no
      // Connected, which must become a typed privilege error, not a StateError.
      final daemon = DaemonClient(
        incoming: incoming.stream,
        send: (_) => unawaited(incoming.close()),
      );
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => daemon,
      );
      final handle = await platform.createClient(config);

      await expectLater(
        handle.connect(exit, ConnectMode.systemVpn, const ConnectOptions()),
        throwsA(
          isA<WarrenPrivilegeError>().having(
            (e) => e.code,
            'code',
            'privilege/daemon-closed',
          ),
        ),
      );
    });

    test('after dispose, a system-VPN connect is rejected', () async {
      final platform = DesktopWarrenSdkPlatform(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => throw StateError('daemon not used'),
      );
      final handle = await platform.createClient(config);
      await handle.dispose();

      // The handle nulled its configure request (with the mnemonic) on dispose,
      // so a later system-VPN connect must not proceed.
      await expectLater(
        handle.connect(exit, ConnectMode.systemVpn, const ConnectOptions()),
        throwsA(isA<StateError>()),
      );
    });
  });

  group('registerWith installs the desktop platform', () {
    test('wraps the provided inner as the active platform instance', () {
      final inner = _FakeInnerPlatform();
      DesktopWarrenSdkPlatform.registerWith(
        inner: inner,
        daemonConnector: () async => throw StateError('not used'),
      );
      expect(WarrenSdkPlatform.instance, isA<DesktopWarrenSdkPlatform>());
    });

    test('a second call with no explicit inner is a no-op, not a re-wrap', () {
      DesktopWarrenSdkPlatform.registerWith(
        inner: _FakeInnerPlatform(),
        daemonConnector: () async => throw StateError('not used'),
      );
      final first = WarrenSdkPlatform.instance;

      DesktopWarrenSdkPlatform.registerWith(
        daemonConnector: () async => throw StateError('not used'),
      );

      // Idempotent: the second call leaves the same instance, never nesting one
      // desktop platform inside another.
      expect(identical(WarrenSdkPlatform.instance, first), isTrue);
    });
  });
}

/// A throwable that mimics a socket-connect failure, without importing dart:io.
class SocketExceptionStub implements Exception {
  const SocketExceptionStub(this.message);
  final String message;
  @override
  String toString() => 'SocketExceptionStub: $message';
}

/// A fake control-plane platform: identity helpers return canned values and
/// `createClient` hands back a recording handle.
class _FakeInnerPlatform extends WarrenSdkPlatform {
  final _FakeInnerHandle handle = _FakeInnerHandle();

  @override
  Future<String> generateMnemonic() async => 'one two three';
  @override
  Future<String> addressFromMnemonic(String mnemonic) async => 'wbADDRESS';
  @override
  Future<String> ss58Encode(String publicKeyHex) async => 'wbENCODED';
  @override
  Future<String> ss58Decode(String address) async => 'deadbeef';
  @override
  Future<WarrenClientHandle> createClient(WarrenClientConfig config) async =>
      handle;
}

/// A recording control-plane handle. Proxy connects return a fake session;
/// system-VPN must never reach here (the desktop handle intercepts it).
class _FakeInnerHandle implements WarrenClientHandle {
  final List<String> calls = [];

  @override
  String get address => 'wbADDRESS';
  @override
  Future<SubscriptionInfo> subscription() async {
    calls.add('subscription');
    return const SubscriptionInfo(expiresAtUnix: 1);
  }

  @override
  Future<void> redeemVoucher(String secret) async => calls.add('redeem');
  @override
  Future<void> deleteAccount() async => calls.add('deleteAccount');
  @override
  Future<TunnelCheck> checkTunnel() async {
    calls.add('checkTunnel');
    return const TunnelCheck(ip: '203.0.113.7', isExit: true);
  }

  @override
  Future<List<ExitInfo>> listExits() async {
    calls.add('listExits');
    return const [];
  }

  @override
  Future<WarrenSessionHandle> connect(
    ExitInfo exit,
    ConnectMode mode,
    ConnectOptions options,
  ) async {
    calls.add('connect:${mode.name}');
    return _FakeProxySession();
  }

  @override
  Future<void> dispose() async => calls.add('dispose');

  String? deviceIdValue;

  @override
  String? get deviceId => deviceIdValue;

  @override
  Future<String?> deviceName() async =>
      deviceIdValue == null ? null : 'quiet otter';

  @override
  Future<WarrenDeviceList> listDevices() async {
    calls.add('listDevices');
    return const WarrenDeviceList(devices: []);
  }

  @override
  Future<void> renameDevice(String deviceId, String name) async =>
      calls.add('renameDevice:$deviceId:$name');

  @override
  Future<void> revokeDevice(String deviceId) async =>
      calls.add('revokeDevice:$deviceId');

  @override
  Future<void> forgetDevice() async => calls.add('forgetDevice');

  @override
  Future<bool> deviceLimitReached() async => true;

  @override
  Stream<bool> get deviceRevoked => Stream.value(true);
}

class _FakeProxySession implements WarrenSessionHandle {
  @override
  ProxyEndpoints? get endpoints => const ProxyEndpoints(
        socks5: '127.0.0.1:51234',
        credentials: ProxyCredentials(username: 'warren', password: 'test'),
      );
  @override
  Stream<ConnectionState> get states => const Stream.empty();
  @override
  Stream<MigrationEvent> get migrationEvents => const Stream.empty();

  @override
  Stream<PinState> get pinStates => Stream.value(PinState.onPin);
  @override
  Future<WarrenForwardedPort> forwardPort(
    ForwardProtocol proto,
    int internalPort,
    String localTarget, {
    PortFollowPolicy policy = PortFollowPolicy.followBestEffort,
    int? pinnedExternalPort,
  }) =>
      throw UnimplementedError();
  @override
  Future<void> disconnect() async {}
}

/// A reactive fake daemon over an in-memory channel: when it receives a connect
/// request it emits [reply] (a state or error event), or nothing if null.
class _FakeDaemon {
  _FakeDaemon({required this.reply}) {
    client = DaemonClient(
      incoming: _incoming.stream,
      send: _onSend,
      onClose: () async => closed = true,
    );
  }

  final DaemonMessage? reply;
  final StreamController<List<int>> _incoming = StreamController<List<int>>();
  final List<List<int>> _sent = [];
  late final DaemonClient client;
  bool closed = false;
  bool _replied = false;

  void _onSend(List<int> frame) {
    _sent.add(frame);
    final reply = this.reply;
    final isConnect = received().any((m) => m is ConnectRequest);
    if (isConnect && !_replied && reply != null && !_incoming.isClosed) {
      _replied = true;
      _incoming.add(
        FrameCodec.encode(utf8.encode(jsonEncode(reply.toJson()))),
      );
    }
    // Mirror the real daemon's teardown protocol: draining (revert running)
    // then the terminal disconnected.
    if (received().isNotEmpty &&
        received().last is DisconnectRequest &&
        !_incoming.isClosed) {
      for (final state in const [
        DaemonConnectionState.draining,
        DaemonConnectionState.disconnected,
      ]) {
        _incoming.add(
          FrameCodec.encode(
            utf8.encode(jsonEncode(StateEvent(state).toJson())),
          ),
        );
      }
    }
  }

  List<DaemonMessage> received() {
    final reader = FrameReader();
    final messages = <DaemonMessage>[];
    for (final frame in _sent) {
      for (final payload in reader.addChunk(frame)) {
        messages.add(
          DaemonMessage.fromJson(
            jsonDecode(utf8.decode(payload)) as Map<String, Object?>,
          ),
        );
      }
    }
    return messages;
  }
}

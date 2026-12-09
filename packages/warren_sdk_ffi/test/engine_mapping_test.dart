import 'package:flutter_test/flutter_test.dart';
import 'package:warren_sdk_ffi/src/engine_mapping.dart';
import 'package:warren_sdk_ffi/src/rust/api/client.dart';
import 'package:warren_sdk_ffi/src/rust/api/datapath.dart';
import 'package:warren_sdk_ffi/src/rust/api/error.dart';
import 'package:warren_sdk_platform_interface/warren_sdk_platform_interface.dart';

/// Unit tests for the bridge-to-public mapping. These need no native engine:
/// the engine error and exit DTO are plain generated data classes.
void main() {
  group('mapEngineError keeps the message and picks the right subtype', () {
    final cases = <WarrenErrorKind, ({Type type, String code})>{
      WarrenErrorKind.identity: (
        type: WarrenIdentityError,
        code: 'identity/engine'
      ),
      WarrenErrorKind.api: (type: WarrenApiError, code: 'api/engine'),
      WarrenErrorKind.discovery: (
        type: WarrenDiscoveryError,
        code: 'discovery/engine'
      ),
      WarrenErrorKind.tunnel: (type: WarrenTunnelError, code: 'tunnel/engine'),
      WarrenErrorKind.privilege: (
        type: WarrenPrivilegeError,
        code: 'privilege/engine'
      ),
    };

    cases.forEach((kind, expected) {
      test('$kind', () {
        final mapped = mapEngineError(
          WarrenFfiError(kind: kind, message: 'redacted detail'),
        );
        expect(mapped.runtimeType, expected.type);
        expect(mapped.code, expected.code);
        expect(mapped.message, 'redacted detail');
      });
    });
  });

  group('mapEngineError types a refused /v3 signed document', () {
    test('a 404 after a verified document as WarrenDocumentWithdrawnError', () {
      final mapped = mapEngineError(
        const WarrenFfiError(
          kind: WarrenErrorKind.discovery,
          message: '/v3/exits answered 404 after a verified document',
          signedDocument: SignedDocumentRefusalDto.withdrawn,
        ),
      );

      expect(mapped, isA<WarrenDiscoveryError>());
      expect(mapped, isA<WarrenDocumentWithdrawnError>());
      expect(mapped.code, 'discovery/document-withdrawn');
      expect(
        mapped.message,
        '/v3/exits answered 404 after a verified document',
      );
    });

    test('a document the anchors refuse as WarrenDocumentRefusedError', () {
      final mapped = mapEngineError(
        const WarrenFfiError(
          kind: WarrenErrorKind.discovery,
          message: 'the signed document of /v3/exits is refused',
          signedDocument: SignedDocumentRefusalDto.refused,
        ),
      );

      expect(mapped, isA<WarrenDiscoveryError>());
      expect(mapped, isA<WarrenDocumentRefusedError>());
      expect(mapped.code, 'discovery/document-refused');
      expect(mapped.message, 'the signed document of /v3/exits is refused');
    });
  });

  group('mapEngineError types a connect whose first session failed', () {
    test('a refusal as WarrenConnectRefusedError with its cause', () {
      final mapped = mapEngineError(
        const WarrenFfiError(
          kind: WarrenErrorKind.tunnel,
          message: 'the session was refused for good (NotAuthorized)',
          fatal: WarrenFatalCauseDto.notAuthorized,
        ),
      );

      expect(mapped, isA<WarrenTunnelError>());
      final refused = mapped as WarrenConnectRefusedError;
      expect(refused.code, 'tunnel/refused');
      expect(refused.cause, WarrenFatalCause.notAuthorized);
      expect(
        refused.message,
        'the session was refused for good (NotAuthorized)',
      );
    });

    test('each refusal of the account standing keeps its own cause', () {
      // The device cap, a revoked device, a refused clock and a ban each
      // reach the app under their own name, never as a missing subscription.
      const crossed = {
        WarrenFatalCauseDto.deviceLimit: WarrenFatalCause.deviceLimit,
        WarrenFatalCauseDto.deviceRevoked: WarrenFatalCause.deviceRevoked,
        WarrenFatalCauseDto.clockSkew: WarrenFatalCause.clockSkew,
        WarrenFatalCauseDto.banned: WarrenFatalCause.banned,
      };
      for (final MapEntry(key: fatal, value: cause) in crossed.entries) {
        final mapped = mapEngineError(
          WarrenFfiError(
            kind: WarrenErrorKind.tunnel,
            message: 'the session was refused for good',
            fatal: fatal,
          ),
        );

        expect(mapped, isA<WarrenConnectRefusedError>(), reason: '$fatal');
        expect((mapped as WarrenConnectRefusedError).cause, cause);
      }
    });

    test('a withdrawn pinned location as WarrenLocationUnavailableError', () {
      final mapped = mapEngineError(
        const WarrenFfiError(
          kind: WarrenErrorKind.tunnel,
          message: 'no session came up within 30 s',
          pinState: PinStateDto.pinnedLocationUnavailable,
        ),
      );

      expect(mapped, isA<WarrenTunnelError>());
      expect(mapped, isA<WarrenLocationUnavailableError>());
      expect(mapped.code, 'tunnel/location-unavailable');
    });

    test('an exit that did not answer within the bound stays untyped', () {
      final mapped = mapEngineError(
        const WarrenFfiError(
          kind: WarrenErrorKind.tunnel,
          message: 'no session came up within 30 s',
          pinState: PinStateDto.connecting,
        ),
      );

      expect(mapped.runtimeType, WarrenTunnelError);
      expect(mapped.code, 'tunnel/engine');
    });
  });

  group('mapEngineError types a ban refusal', () {
    test('as a WarrenAccountBannedError, still a WarrenApiError', () {
      final mapped = mapEngineError(
        WarrenFfiError(
          kind: WarrenErrorKind.api,
          message: 'the account is banned',
          ban: BanRefusalDto(
            reason: BanReasonDto.portForwardingAbuse,
            lapsesAtUnixSecs: BigInt.from(1790336000),
          ),
        ),
      );

      expect(mapped, isA<WarrenApiError>());
      final banned = mapped as WarrenAccountBannedError;
      expect(banned.code, 'api/banned');
      expect(banned.message, 'the account is banned');
      expect(banned.reason, BanReason.portForwardingAbuse);
      expect(banned.lapsesAtUnixSecs, 1790336000);
    });

    test('keeps an absent lapse absent and an unknown reason as other', () {
      const dto = WarrenFfiError(
        kind: WarrenErrorKind.api,
        message: 'the account is banned',
        ban: BanRefusalDto(reason: BanReasonDto.other),
      );

      final banned = mapEngineError(dto) as WarrenAccountBannedError;

      expect(banned.reason, BanReason.other);
      expect(banned.lapsesAtUnixSecs, isNull);
    });
  });

  group('mapEngineError types a clock refusal', () {
    test('as a WarrenClockSkewError, still a WarrenApiError', () {
      final mapped = mapEngineError(
        const WarrenFfiError(
          kind: WarrenErrorKind.api,
          message: 'the server refused the request timestamp',
          clockSkew: ClockSkewDto(offsetSecs: -3600),
        ),
      );

      expect(mapped, isA<WarrenApiError>());
      final skew = mapped as WarrenClockSkewError;
      expect(skew.code, 'api/clock-skew');
      expect(skew.offsetSecs, -3600);
      expect(skew.message, contains('clock'));
      expect(skew.message, contains('date and time'));
    });

    test('keeps an unknown offset unknown', () {
      final skew = mapEngineError(
        const WarrenFfiError(
          kind: WarrenErrorKind.api,
          message: 'the server refused the request timestamp',
          clockSkew: ClockSkewDto(),
        ),
      ) as WarrenClockSkewError;

      expect(skew.offsetSecs, isNull);
    });
  });

  group('exitInfoFromDto', () {
    test('maps the public exit fields', () {
      final dto = ExitInfoDto(
        id: 'exit-1',
        country: 'RO',
        city: 'Bucharest',
        supportsIpv6: true,
        coverDomain: 'cover.example.com',
        weight: BigInt.from(42),
        isActive: true,
      );
      final info = exitInfoFromDto(dto);
      expect(info.id, 'exit-1');
      expect(info.country, 'RO');
      expect(info.city, 'Bucharest');
      expect(info.supportsIpv6, isTrue);
      expect(info.coverDomain, 'cover.example.com');
      expect(info.weight, 42);
      expect(info.isActive, isTrue);
    });
  });

  group('tunnelCheckFromDto', () {
    test('maps an exit hit with location', () {
      const dto = TunnelCheckDto(
        ip: '203.0.113.7',
        isExit: true,
        country: 'NL',
        city: 'Amsterdam',
      );
      final check = tunnelCheckFromDto(dto);
      expect(check.ip, '203.0.113.7');
      expect(check.isExit, isTrue);
      expect(check.country, 'NL');
      expect(check.city, 'Amsterdam');
    });

    test('maps a non-exit with no location', () {
      const dto = TunnelCheckDto(ip: '192.0.2.7', isExit: false);
      final check = tunnelCheckFromDto(dto);
      expect(check.isExit, isFalse);
      expect(check.country, isNull);
      expect(check.city, isNull);
    });
  });

  group('mapMigrationEvent', () {
    test('maps each outcome and keeps the advisory fields', () {
      final dto = MigrationEventDto(
        deadlineUnixSecs: BigInt.from(1767225600),
        reasonCode: 3,
        outcome: MigrationOutcomeDto.completed,
      );
      expect(
        mapMigrationEvent(dto),
        const MigrationEvent(
          deadlineUnixSecs: 1767225600,
          reasonCode: 3,
          outcome: MigrationOutcome.completed,
        ),
      );
      expect(
        mapMigrationEvent(
          MigrationEventDto(
            deadlineUnixSecs: BigInt.from(1767225600),
            reasonCode: 0,
            outcome: MigrationOutcomeDto.migrating,
          ),
        ).outcome,
        MigrationOutcome.migrating,
      );
      expect(
        mapMigrationEvent(
          MigrationEventDto(
            deadlineUnixSecs: BigInt.from(1767225600),
            reasonCode: 0,
            outcome: MigrationOutcomeDto.cancelledPortConflict,
          ),
        ).outcome,
        MigrationOutcome.cancelledPortConflict,
      );
    });

    test('the u64::MAX sentinel becomes a null soft-drain deadline', () {
      final dto = MigrationEventDto(
        // u64::MAX on the wire means "soft drain, no hard-close deadline".
        deadlineUnixSecs: (BigInt.one << 64) - BigInt.one,
        reasonCode: 0,
        outcome: MigrationOutcomeDto.migrating,
      );
      expect(mapMigrationEvent(dto).deadlineUnixSecs, isNull);
    });
  });

  group('mapPortFollowOutcome', () {
    test('maps each kind to its sealed subtype', () {
      expect(
        mapPortFollowOutcome(
          const PortFollowOutcomeDto(
            kind: PortFollowOutcomeKindDto.kept,
            port: 51820,
          ),
        ),
        const PortKept(port: 51820),
      );
      expect(
        mapPortFollowOutcome(
          const PortFollowOutcomeDto(
            kind: PortFollowOutcomeKindDto.changed,
            previousPort: 51820,
            port: 40000,
          ),
        ),
        const PortChanged(previousPort: 51820, port: 40000),
      );
      expect(
        mapPortFollowOutcome(
          const PortFollowOutcomeDto(
            kind: PortFollowOutcomeKindDto.conflictStayed,
            port: 51820,
          ),
        ),
        const PortConflictStayed(pinnedPort: 51820),
      );
      expect(
        mapPortFollowOutcome(
          const PortFollowOutcomeDto(kind: PortFollowOutcomeKindDto.failed),
        ),
        const PortFollowFailed(),
      );
    });

    test('an entitlement refusal keeps whether one was presented', () {
      for (final presented in [true, false]) {
        expect(
          mapPortFollowOutcome(
            PortFollowOutcomeDto(
              kind: PortFollowOutcomeKindDto.notAuthorized,
              entitlementPresented: presented,
            ),
          ),
          PortForwardNotAuthorized(entitlementPresented: presented),
        );
      }
    });

    test('a ban keeps its reason and its lapse', () {
      expect(
        mapPortFollowOutcome(
          PortFollowOutcomeDto(
            kind: PortFollowOutcomeKindDto.banned,
            banReason: BanReasonDto.portForwardingAbuse,
            banLapsesAtUnixSecs: BigInt.from(1790000000),
          ),
        ),
        const PortForwardBanned(
          reason: BanReason.portForwardingAbuse,
          lapsesAtUnixSecs: 1790000000,
        ),
      );
      expect(
        mapPortFollowOutcome(
          const PortFollowOutcomeDto(
            kind: PortFollowOutcomeKindDto.banned,
            banReason: BanReasonDto.other,
          ),
        ),
        const PortForwardBanned(reason: BanReason.other),
      );
    });

    test('a first grant maps to PortChanged with no previous port', () {
      expect(
        mapPortFollowOutcome(
          const PortFollowOutcomeDto(
            kind: PortFollowOutcomeKindDto.changed,
            port: 40000,
          ),
        ),
        const PortChanged(port: 40000),
      );
    });

    test('a port-bearing kind missing its port degrades to failed', () {
      // A malformed event must never throw in the mapping layer: the safe
      // reading of an outcome without its port is "not established, retrying".
      for (final kind in [
        PortFollowOutcomeKindDto.kept,
        PortFollowOutcomeKindDto.changed,
        PortFollowOutcomeKindDto.conflictStayed,
      ]) {
        expect(
          mapPortFollowOutcome(PortFollowOutcomeDto(kind: kind)),
          const PortFollowFailed(),
          reason: '$kind without a port must degrade to PortFollowFailed',
        );
      }
    });
  });

  group('portFollowPolicyToDto', () {
    test('maps each public policy to its bridge value', () {
      expect(
        portFollowPolicyToDto(PortFollowPolicy.followBestEffort),
        PortFollowPolicyDto.followBestEffort,
      );
      expect(
        portFollowPolicyToDto(PortFollowPolicy.keepPortOrStay),
        PortFollowPolicyDto.keepPortOrStay,
      );
      expect(
        portFollowPolicyToDto(PortFollowPolicy.disabled),
        PortFollowPolicyDto.disabled,
      );
    });
  });

  group('mapConnectionState', () {
    test('maps each engine state to its sealed subtype', () {
      expect(
        mapConnectionState(ConnectionStateDto.connecting),
        const Connecting(),
      );
      expect(
        mapConnectionState(ConnectionStateDto.connected),
        const Connected(),
      );
      expect(
        mapConnectionState(ConnectionStateDto.reconnecting),
        const Reconnecting(),
      );
      // A maintenance drain must map to the distinct Draining state, not to the
      // terminal ConnectionFailed it used to collapse into.
      expect(
        mapConnectionState(ConnectionStateDto.draining),
        const Draining(),
      );
      expect(
        mapConnectionState(ConnectionStateDto.failed),
        isA<ConnectionFailed>().having((s) => s.code, 'code', 'tunnel/failed'),
      );
    });

    test('a bare failed state carries no fatal cause', () {
      expect(
        mapConnectionState(ConnectionStateDto.failed),
        isA<ConnectionFailed>().having((s) => s.cause, 'cause', isNull),
      );
    });
  });

  group('mapPinState', () {
    test('maps each engine pin state to its own public value', () {
      expect(mapPinState(PinStateDto.onPin), PinState.onPin);
      // Connecting must stay distinct from onPin: an app would otherwise show
      // a session up while no traffic leaves through the pinned exit.
      expect(mapPinState(PinStateDto.connecting), PinState.connecting);
      expect(
        mapPinState(PinStateDto.pinnedLocationUnavailable),
        PinState.pinnedLocationUnavailable,
      );
      expect(mapPinState(PinStateDto.outsidePin), PinState.outsidePin);
    });

    test('every engine pin state has a public counterpart', () {
      expect(
        PinStateDto.values.map(mapPinState).toSet(),
        PinState.values.toSet(),
      );
    });
  });

  group('mapFatalCause', () {
    test('maps each engine fatal cause to its own distinct public kind', () {
      // The taxonomy must NOT collapse: a consumer has to tell "renew the
      // subscription" from "too many devices" from an opaque refusal to react.
      expect(
        mapFatalCause(WarrenFatalCauseDto.notAuthorized),
        WarrenFatalCause.notAuthorized,
      );
      expect(
        mapFatalCause(WarrenFatalCauseDto.deviceLimit),
        WarrenFatalCause.deviceLimit,
      );
      expect(
        mapFatalCause(WarrenFatalCauseDto.policyRefused),
        WarrenFatalCause.policyRefused,
      );
      expect(
        mapFatalCause(WarrenFatalCauseDto.banned),
        WarrenFatalCause.banned,
      );
      expect(
        mapFatalCause(WarrenFatalCauseDto.noReachableEntry),
        WarrenFatalCause.noReachableEntry,
      );
      expect(
        mapFatalCause(WarrenFatalCauseDto.clockSkew),
        WarrenFatalCause.clockSkew,
      );
      expect(
        mapFatalCause(WarrenFatalCauseDto.updateRequired),
        WarrenFatalCause.updateRequired,
      );
      // A connect refused for a device revoked from another device of the
      // account is told apart from a missing subscription.
      expect(
        mapFatalCause(WarrenFatalCauseDto.deviceRevoked),
        WarrenFatalCause.deviceRevoked,
      );
      // An account that moved to another recovery phrase is terminal, told
      // apart from an update.
      expect(
        mapFatalCause(WarrenFatalCauseDto.accountClosed),
        WarrenFatalCause.accountClosed,
      );
      // Every engine kind reaches its own public kind: no two collapse.
      final mapped = WarrenFatalCauseDto.values.map(mapFatalCause).toList();
      expect(mapped.toSet().length, WarrenFatalCauseDto.values.length);
    });

    test('a null bridge cause is transient exhaustion, not a fatal cause', () {
      expect(mapFatalCause(null), isNull);
    });
  });

  group('connectionFailed', () {
    test('a null cause is plain retry exhaustion', () {
      expect(
        connectionFailed(null),
        const ConnectionFailed(
          code: 'tunnel/failed',
          message: 'the connection failed and will not be retried',
        ),
      );
    });

    test('a banned account names the revocation, not a policy refusal', () {
      final failed = connectionFailed(WarrenFatalCause.banned);

      expect(failed.code, 'tunnel/banned');
      expect(
        failed.message,
        'the account is revoked; renewing the subscription does not help',
      );
    });

    test('a network that routes no entry says to change network', () {
      final failed = connectionFailed(WarrenFatalCause.noReachableEntry);

      expect(failed.code, 'tunnel/no-reachable-entry');
      expect(
        failed.message,
        "no entry relay is reachable on this network's address families; "
        'change network, or unpin an entry country this network cannot reach',
      );
    });

    test('an account that moved says to sign in with the new phrase', () {
      final failed = connectionFailed(WarrenFatalCause.accountClosed);

      expect(failed.code, 'tunnel/account-closed');
      expect(
        failed.message,
        'this account moved to another recovery phrase; sign in with the new '
        'phrase',
      );
    });

    test('a seal below the exits floor says to update the app', () {
      final failed = connectionFailed(WarrenFatalCause.updateRequired);

      expect(failed.code, 'tunnel/update-required');
      expect(
        failed.message,
        'the exits refuse the encryption this version can offer; update the '
        'app',
      );
    });

    test('a device clock two exits refused says to set it to automatic', () {
      final failed = connectionFailed(WarrenFatalCause.clockSkew);

      expect(failed.code, 'tunnel/clock-skew');
      expect(
        failed.message,
        "two servers refused this device's time; set the date and time to "
        'automatic',
      );
    });

    test('each fatal cause yields a distinct code and carries the cause', () {
      final byCause = {
        for (final cause in WarrenFatalCause.values)
          cause: connectionFailed(cause),
      };
      // The public state carries the machine-readable cause so a consumer can
      // stop on it.
      for (final entry in byCause.entries) {
        expect(entry.value.cause, entry.key);
      }
      // Distinct code per cause: a consumer branching on `code` alone still
      // distinguishes an expired subscription from a device-limit rejection.
      final codes = byCause.values.map((f) => f.code).toSet();
      expect(codes.length, WarrenFatalCause.values.length);
      expect(codes, isNot(contains('tunnel/failed')));
    });
  });
}

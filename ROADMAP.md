# Roadmap

Phased plan for `warren-sdk-dart`. Each phase is independently testable. Tunnel
features are only "done" once validated against a real exit (same rule as the
Rust engine). Desktop is the priority, so Mode A and the desktop daemon come
before mobile extensions.

## P0: Foundations (this scaffold)

- [x] Repository, pub workspace, federated-plugin layout.
- [x] Architecture, decision records, conventions (`CLAUDE.md`), roadmap.
- [x] Package skeletons: facade, platform interface, ffi, riverpod.
- [x] Public facade API surface (models, `WarrenClient`, sessions, errors) as
      framework-agnostic Dart, with the platform interface it talks to.
- [x] Lints/tooling green: `dart analyze`, `dart format --set-exit-if-changed`.

## P1: Identity slice over the real engine (Mode A, in-process)

The first vertical slice, mirroring how the Rust engine started with identity.

- [x] `native/warren_sdk_frb`: FRB glue crate wrapping `warren-sdk` identity
      helpers (generate mnemonic, address from mnemonic, SS58 encode/decode,
      sign request).
- [x] FRB codegen producing the Dart bindings (checked in under `lib/src/rust`).
- [x] `warren_sdk_ffi` implements the identity part of the platform interface,
      with lazy one-shot native init and redacted error mapping.
- [x] Golden-vector tests: replay `vectors/identity.json` through the Dart
      facade against the real engine so the surface is wire-identical to every
      sibling SDK.
- [ ] cargokit app-bundling build for `warren_sdk_ffi` (Android/iOS/desktop).
      Deferred: it only takes effect at `flutter build`/`flutter run` time, which
      is out of scope for this automated environment. The host-side conformance
      test builds the engine with `cargo build` directly. See
      `packages/warren_sdk_ffi/NATIVE_BUILD.md`.

## P2: Account API (Mode A)

- [x] FRB wrap of `WarrenClient` create + account calls (subscription expiry,
      redeem voucher, list exits) behind an opaque `WarrenClientFrb`.
- [x] Facade `WarrenClient.create`, `subscription`, `redeemVoucher`,
      `listExits`, `selectExit`, backed by an `FfiClientHandle`.
- [x] Error mapping: typed engine error (`WarrenFfiError`) to sealed Dart
      `WarrenError`, redacted, unit-tested per category.
- [x] Live happy-path validated against the real test backend
      (`api.warrenbrowse.com`): `test/account_live_test.dart` passes (create,
      subscription, listExits). Run with `WARREN_MNEMONIC`, `WARREN_API_BASE`,
      `WARREN_SERVER_PIN` set.
- [x] Account deletion: `WarrenClient.deleteAccount` (signed `DELETE /v1/account`)
      for app-store compliance. Unit-tested through the facade.
- [x] Anti-censorship API fallback: `WarrenClient.create(apiAlternativeHosts: ...)`
      wires the engine's alternative-host + no-SNI retry machinery.
- [ ] Remaining account endpoints (Apple IAP init/check, `pull_pending_voucher`,
      support/incident reports) exist in the engine but are not bridged yet; they
      are platform-specific or secondary to the proxy integration.

## P3: Proxy datapath (Mode A, the default mode)

- [x] FRB wrap of `connect(proxy)` returning an opaque session handle, plus a
      connection-state `Stream` (broadcast, current-state-first).
- [x] Facade `WarrenSession` with `endpoints` (SOCKS5/HTTP), `states`,
      `disconnect`.
- [x] Multihop support surfaced: proxy mode always uses the supervised multihop
      datapath, which real exits require.
- [x] Exit failover surfaced: `ConnectOptions.failoverExits` drives the engine's
      `start_proxy_multihop_supervised_failover` over a prioritized candidate list,
      so one broken exit no longer wedges the session. Unit-tested through the
      facade; a live multi-exit rotation is still pending.
- [x] Exit metadata surfaced on `ExitInfo` (`coverDomain`, `weight`, `isActive`)
      so an app can pre-filter undialable (cover-domain) or inactive exits.
- [x] DNS-over-tunnel: the engine resolves at the exit gateway by default
      (`ProxyConfig.dns_server = None`).
- [x] IPv6 unblocked: `WarrenClient.create(requestIpv6: ...)` (default on) asks
      the exit for a dual-stack allocation; granted v6 egress is routed through
      the tunnel. Needs engine `v0.0.2` (`request_ipv6()`); live-validated.
- [x] End-to-end validation against a real exit: `test/connect_live_test.dart`
      passes, establishing a real multihop proxy session that reaches `Connected`
      (env-gated, same vars as P2).

## P4: Desktop System VPN (Mode B, privileged)

- [x] IPC protocol and app-side client (`warren_sdk_desktop`): length-prefixed
      framing, typed framed-JSON messages, a transport-agnostic `DaemonClient`,
      and a real Unix-socket transport, unit-tested against an in-memory and an
      in-process socket daemon. See `IPC.md`.
- [x] Rust daemon binary (`native/warrend`) embedding `warren-sdk` +
      `warren-tun`, serving the IPC protocol over a Unix socket; one session per
      connection, with graceful SIGINT/SIGTERM teardown so a stop always restores
      the host network. Socket restricted to the invoking user. Every stop ends
      the session at its exit before the teardown (engine `TunDatapathHandle`
      `close` / `end_session`), so a reconnect is not refused as the device
      limit by the serials of sessions left open.
- [x] warrend runs the engine's supervised TUN datapath (`warren-sdk`
      `start_tun_supervised*`, `SupervisedTunHandle`): a session whose exit
      restarts is redialed, one whose exit is gone moves to a failover exit or
      waits on its pin, the kill switch holds in between, and the app is told
      each change (`reconnecting` with its cause, `connected`, a typed fatal
      `error`). Linux validated against real exits on the third bench; the
      macOS runtime is not validated yet, and macOS does not fail over to an
      exit at another endpoint (`IPC.md`, Supervision).
- [x] macOS system-VPN TUN control path live-validated against a real exit:
      `test/daemon_tun_rooted_live_test.dart` opens `utun`, applies `ifconfig` +
      `route` split-default + `pfctl` killswitch, reaches `Connected`, and fully
      restores routing + pf on teardown (route back to physical, egress works,
      no leftovers). Engine v0.0.5 adds the macOS routing layer (physical-gateway
      discovery via `netstat` works behind an active VPN; fail-safe revert).
- [x] macOS TUN raw-IP DATA egress live-validated (engine v0.0.6): the rooted test
      asserts the public egress IP becomes the exit's (no skip), and passes 3/3.
      Root cause was the utun 4-byte AF header serialized in native byte order;
      it must be network byte order (`to_be_bytes`), confirmed against the `tun`
      crate warren-app uses. The first probe after a fresh tunnel can drop (TCP/
      TLS/PMTU warmup), so the test polls a few times.
- [x] Wire `DaemonClient` into a `WarrenSdkPlatform` implementation (system-VPN
      connect path): `DesktopWarrenSdkPlatform` (in `warren_sdk_desktop`) delegates
      control-plane + proxy mode to the in-process engine and drives the daemon for
      `ConnectMode.systemVpn` (configure -> connect -> await `Connected` -> session
      with no proxy endpoints). `registerWith()` installs it. Unit-tested with a
      fake daemon + inner; no native engine or live daemon needed.
- [ ] Privilege bootstrap per OS (polkit / launchd helper / Windows service +
      single UAC elevation). Dev-only passwordless run for local testing:
      `native/warrend/scripts/dev-sudoers.sh` (NOT production wiring; it grants
      a root-owned copy of the daemon with a pinned argument list only).
- [ ] Linux/Windows rooted TUN bring-up validation (the routing layer exists;
      validate on those hosts). A CI job for this must isolate the tunnel in a
      Linux network namespace (like warren-core `netns-e2e.yml` /
      `bench/scripts/netns-e2e-dataplane.sh`): running the current host-routing
      rooted test on a shared self-hosted runner would hijack the runner's default
      route and break it. The daemon would run inside the netns (with veth + NAT
      for egress) and need `WARREN_MNEMONIC` as a repo secret.

## P5: Mobile System VPN (Mode B)

- [x] App-side control (`warren_sdk_mobile`): `MobileVpnController` over method
      and event channels, with state/error mapping, unit-tested with mocked
      channels. See `MOBILE.md`.
- [ ] Android `VpnService` foreground + JNI to the engine.
- [ ] iOS / macOS `NEPacketTunnelProvider` + engine C ABI; control via
      `NETunnelProviderManager`, status over the app group.
- [ ] Per-platform real-device validation against a real exit (needs devices and
      `flutter build`; gated, validated on device).

## P6: Port forwarding and advanced features

- [x] Reconnect/backoff supervision surfaced as state-stream transitions: the
      proxy datapath is supervised, so `Reconnecting` is emitted between epochs
      (mapped and tested).
- [x] Planned-maintenance migration surfaced as a distinct `Draining` state
      (ADR 36): when an exit signals a drain the supervisor migrates proactively,
      so the app can show "switching server" instead of a spurious failure. The
      engine emitted this already; the bridge previously collapsed it into
      `Failed` and now maps it correctly (regression-tested).
- [x] DAITA exposed via `WarrenClient.create` (`daita`, `daitaMachine`). The
      engine configures DAITA at client-build time, so it lives on the client
      config, not `ConnectOptions`; forwarding is unit-tested.
- [x] NAT-PMP port forward surfaced: `WarrenSession.forwardPort` returns a
      self-healing `WarrenForwardedPort` (external-port watch stream) over the
      supervised datapath. Unit-tested through the facade; a live validation
      against a real exit with an external peer is still pending.
- [x] Backend-authoritative connectivity check: `WarrenClient.checkTunnel`
      (signed `GET /v1/check`) reports whether traffic egresses a registered exit
      and which one. In proxy mode the control-plane call is direct, so the
      data-plane leak check probes through the local proxy (see the example app).

## P7: Optional integrations and polish

- [x] `warren_sdk_riverpod`: Riverpod 3 providers for the client, subscription,
      exits and live connection state, unit-tested with `ProviderContainer` over
      a fake platform.
- [x] CI: format, analyze, unit tests, golden-vector replay (builds the engine),
      and an FRB-codegen drift check (`.github/workflows/ci.yml`).
- [x] Usage example (`packages/warren_sdk/example`). A full Flutter example app
      ships with desktop/mobile app integration.
- [x] Public API documented; `flutter analyze` enforces `public_member_api_docs`
      across the workspace.

## Cross-cutting (every phase)

- TDD: test first, minimal pass, refactor green.
- No-log discipline and zeroization respected across the bridge.
- Shared `vectors/` are the contract; never edit a vector to pass a test.

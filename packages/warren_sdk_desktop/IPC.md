# Warren desktop daemon IPC

Mode B (system VPN) runs the privileged datapath out of process, the same shape
as Mullvad and Tailscale: a long-lived **Warren daemon** owns the TUN device,
routing and killswitch; the app drives it over a local socket. This document is
the contract a daemon must implement; `warren_sdk_desktop` is the app-side
client.

## Transport

- Linux/macOS: a Unix domain socket, at `/var/run/warrend/warrend.sock` unless
  the daemon is given a path. The daemon creates it owner-only (mode `0600` from
  the moment it is bound) and, when launched via `sudo`, hands it to the invoking
  user (`SUDO_UID:SUDO_GID`) so that user's unprivileged app can drive it. Its
  directory must be owned by root (or by the daemon's own account) and not
  writable by any other account unless sticky; the daemon creates a missing one
  with mode `0755` and refuses any other, and it only ever removes a stale
  *socket* at the path, never another kind of file. One daemon serves a socket:
  it holds an exclusive lock on `<socket>.lock` beside it, so a second daemon
  refuses to start without ever connecting to the first. Windows: a named pipe
  with an equivalent ACL (no Windows daemon exists yet).
- Filesystem permissions are only a backstop: the daemon authenticates every
  connection's peer uid (`getpeereid` / `SO_PEERCRED`) and accepts only the
  account that launched it (sudo's invoker) or root, so a shared group or a
  permissive umask cannot let another user drive the root daemon.
- The app authenticates the daemon the same way before it sends anything:
  `connectDaemonSocket` reads the account serving the socket from the kernel
  (`LOCAL_PEERCRED` / `SO_PEERCRED`) and refuses any account but root with a
  `privilege/daemon-untrusted` error, failing closed where the platform cannot
  tell. The `configure` request carries the mnemonic, so a listener another
  local account planted at the socket path never receives it.
- The daemon serves exactly one session at a time. A second, concurrent
  connection is refused (it receives a `privilege` error and is dropped) rather
  than allowed to tear down the live tunnel; only the owner connection's close
  reverts routing.
- The app default, `defaultDaemonSocketPath`, is the daemon default.
- The daemon runs every tool it spawns (and the engine spawns on its behalf)
  from a fixed `PATH` (`/usr/sbin:/usr/bin:/sbin:/bin`) and keeps nothing else
  from its launcher's environment but `SUDO_UID` / `SUDO_GID`.
- Framing: each message is a 4-byte big-endian length prefix followed by that
  many bytes of UTF-8 JSON, capped at 16 MiB. See `FrameCodec` / `FrameReader`.

## State directory

The daemon keeps the anchors its clients follow in a state directory of its
own, never one the app names: `/var/lib/warrend` on Linux and
`/Library/Application Support/Warren` on macOS, or the second argument
(`warrend [SOCKET_PATH [STATE_DIR]]`). It holds the succession statements the
anchors were followed along (`anchors`) and the `/v3` routes a client verified
a document from (`anchors.v3-seen`), so a client of a later connect, or of a
restarted daemon, verifies under the generation reached and refuses a `404` on
such a route instead of reading its legacy route. The daemon creates the
directory with mode `0700` when it is missing and refuses to start when it is a
link, belongs to another account, opens to group or others, cannot hold the
store, or sits under a directory another account can rearrange (one not owned
by root or the daemon's account, or writable by group or others without the
sticky bit): another account able to rewrite or swap it could clear those
marks. A marks file that is damaged, empty or cannot be read does not stop the
daemon: it heals to every `/v3` document route marked and is rewritten as
`{"all_routes_marked":true}`, so a `404` on any `/v3` document route is refused
from then on, and no mark the file held is lost.

## Messages

App to daemon (requests):

| `type` | Fields | Meaning |
|---|---|---|
| `configure` | `mnemonic`, `apiBase`, `serverPubkeyPin`, `multihopRootPin?`, `daita?`, `daitaMachine?`, `requestIpv6?`, `lockdown?`, `appVersion?`, `deviceId?`, `deviceName?` | Bind identity + account API and the client build options. The daemon derives and zeroizes the key; it never logs the mnemonic. With all three device fields it registers the app's own device (warren-core doc 115), so the install is one device of its account; any other combination of them is refused. When `serverPubkeyPin`, and `multihopRootPin` if given, are keys of exactly one environment this build ships anchors for (the SDK's `TrustAnchors::from_pins`), the client reads the signed documents from `/v3` under that environment's composite anchors, and a legacy route only on a `404` from a `/v3` route no client of the daemon ever verified a document from. The anchor generation reached and those routes are kept in the daemon's state directory (see "State directory"), across connects and daemon restarts. |
| `connect` | `exitPubkeyHex`, `dnsOverTunnel`, `failoverExitPubkeysHex?`, `pinPolicy?` | Bring up a supervised system-VPN session (see "Supervision" below). With neither optional field, the session stays on `exitPubkeyHex` (the exit's id from `listExits`) and redials it whenever it ends. `failoverExitPubkeysHex`: more exits in priority order; the session stays on the first that connects, keeps redialing it while it restarts, and moves to the next when it does not come back. `pinPolicy` (`strict` or `prefer`, with no failover exit): the exit is pinned through the signed exit list; while the list withdraws it the session waits for it (`strict`) or runs through another exit until it is back (`prefer`). Answered by `connected` once the first session forwards and the kill switch holds, or by an `error`. |
| `disconnect` | none | End the session at its exit, then tear the datapath down (restore the network, or under lockdown hold warrend's own block). Answered by `draining`, then `disconnected`. |

Daemon to app (events):

| `type` | Fields | Meaning |
|---|---|---|
| `state` | `state` (`connecting`/`connected`/`reconnecting`/`draining`/`failed`/`disconnected`), `cause?`, `pin?`, `exitIndex?` | Connection-state transition. The optional fields come from a supervised session: `cause` says why it is reconnecting (`sessionClosed`, `egressDead`, `pathMoved`, `drained`, `hostRequested`, `endpointRefused`), `pin` where it stands against its pin (`onPin`, `connecting`, `pinnedLocationUnavailable`, `outsidePin`), `exitIndex` which requested exit carries it (0 for `exitPubkeyHex`, then the failover exits in order). A client that does not know them ignores them. |
| `error` | `kind` (`identity`/`api`/`discovery`/`tunnel`/`privilege`), `message` (redacted), `clockSkew?`, `fatalCause?`, `signedDocument?` | A failure; never carries key, address or IP. A `fatalCause` (`notAuthorized`, `deviceLimit`, `banned`, `policyRefused`, `noReachableEntry`, `clockSkew`, `updateRequired`, `deviceRevoked`, `accountClosed`) is definitive: the client reads it as a terminal failed state. `deviceRevoked` is also sent once, mid-session, when the configured device is revoked from another device of the account; the app then disconnects, forgets the device and asks for the recovery phrase. A `signedDocument` (`refused`, `withdrawn`, with `kind` `discovery`) says a `/v3` signed document was refused under the anchors the daemon's client follows: `refused` for a document those anchors refuse, `withdrawn` for a `404` on a `/v3` route a client of the daemon verified a document from, marks the daemon keeps in its state directory. |

## Supervision

The session is the engine's supervised TUN datapath (`SupervisedTunHandle` of
`warren-sdk`), the same supervisor the in-process proxy runs:

- A session that ends (its exit restarted, its idle timeout, the in-tunnel
  egress probe finding the exit forwarding nothing, a network change it could
  not follow) is redialed at the engine's backoff, with no user action. The
  daemon sends `reconnecting` with its `cause`, then `connected` when a new
  session forwards. A fleet rollout restarts every exit: the fleet's exits
  answer again 0.2 to 1.8 s after a restart.
- An exit that restarts hands the client a new inner address: the TUN device
  takes it before the new session is published, and the routes, the DNS push
  and the kill switch stay installed throughout. A connection the user's
  applications held on the old address does not survive; new ones work from
  `connected`.
- Between two sessions the kill switch holds: what the host sends into the
  TUN device is dropped, and only the daemon's own marked sockets (the
  redial, the control plane) leave.
- A refusal no redial heals (no subscription, the device cap, a ban, a clock
  two exits refused, a seal the exits refuse) stops the supervisor: the daemon
  sends an `error` with its `fatalCause` at once, which the client reads as a
  terminal failure. The kill switch keeps holding until the user disconnects
  (which restores the network, or under lockdown holds the block); a later
  `connect` starts a new session.
- A pinned session whose exit the signed list withdraws reads `reconnecting`
  with `pin: pinnedLocationUnavailable` (strict), or `connected` with
  `pin: outsidePin` (prefer) while another exit carries it.
- macOS (open, runtime not validated): the carrier's escape is keyed on the
  first session's endpoint (a host route and a pf pass), so a redial to the
  same endpoint heals a restart, and a candidate at another endpoint is
  refused at its dial: the daemon then sends `reconnecting` with
  `cause: endpointRefused`, and the session waits for that endpoint. In the
  SDK, a two-hop circuit is dialed at its entry relay, so a failover between
  exits behind one entry keeps the endpoint and is dialable by construction;
  this IPC names single-hop exits only.

## Daemon responsibilities (the privileged, gated half)

The daemon embeds the audited engine (`warren-sdk` + `warren-tun`) and is the
only component that needs privilege. It must:

1. Authenticate the peer by uid (`getpeereid` / `SO_PEERCRED`), not by socket
   permissions alone, before honoring `configure`, and refuse any second session.
2. Build the engine client and the multihop tunnel, mapping engine errors to the
   `error` event categories above.
3. Own the TUN device, split-default routing, DNS push and the killswitch, and
   tear them all down on `disconnect` or daemon exit (fail-closed).
   Every stop (`disconnect`, SIGINT, SIGTERM, the owner connection gone, a
   `connect` that replaces a live session) first ends the session at its exit,
   while the killswitch still holds, so the close leaves by the carrier and
   nothing else leaves; only then are the routes, DNS and killswitch reverted,
   or kept installed when the stop holds the block (lockdown, a vanished
   owner). A session left open would keep its token serial at the exit for
   the idle timeout, and five of them refuse the wallet's next session as the
   device limit. The end is bounded: an exit that is dead or silent delays
   the restore (or the held block) by 1.5 s at most.
4. Bootstrap privilege per OS: polkit (Linux), a launchd helper (macOS) or a
   Windows service, with a single elevation.

These steps require root and real routing, so they are validated on a target
host, not in the SDK's automated tests. The app-side protocol and client in this
package are covered by unit tests against an in-memory daemon.

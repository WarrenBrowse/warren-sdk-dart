//! Warren SDK desktop system-VPN daemon (Mode B).
//!
//! Owns the privileged TUN datapath through the audited `warren-sdk` engine and
//! serves the SDK IPC protocol (see [`protocol`]) over a Unix socket. Exactly one
//! IPC connection, from the launching account or root, drives one session: a
//! second, concurrent connection is refused rather than allowed to tear down the
//! live session.
//!
//! # Kill-switch posture (shared contract)
//!
//! The stop-time firewall posture follows the cross-client matrix
//! (`warren_contract::killswitch`, mirrored in [`posture`]):
//!
//! - USER-INTENDED stops (IPC `disconnect`, SIGINT/SIGTERM) tear the rules
//!   down and restore the host network, UNLESS lockdown mode is configured on,
//!   in which case a warrend-owned block-all artifact keeps holding.
//! - ABNORMAL ends fail CLOSED: the owner connection vanishing mid-session, a
//!   panic (release builds abort), or a SIGKILL all leave the installed
//!   kernel ruleset blocking off-tunnel traffic. No leak, no connectivity.
//!
//! Fail-closed never means bricked: the next daemon start reconciles the stale
//! state ([`netblock::startup_reconcile`]) and `warrend revert` is the manual
//! escape that needs no healthy daemon (see [`HELP`]).
//!
//! Run as root (TUN needs privilege). The socket path is the first argument, or
//! [`DEFAULT_SOCKET`]; the state directory the second, or
//! [`state_dir::DEFAULT_STATE_DIR`].

mod cmd;
mod control_socket;
mod device;
mod netblock;
mod posture;
mod protocol;
mod state_dir;
mod supervision;

use std::ffi::OsString;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use warren_sdk::api::ClientError;
use warren_sdk::discovery::VerifiedExit;
use warren_sdk::identity::WarrenIdentity;
use warren_sdk::product::TrustAnchors;
use warren_sdk::{
    AnchorStore, Circuit, SdkError, SupervisedTunHandle, WarrenClient, WarrenClientBuilder,
};
use zeroize::Zeroize;

/// How the daemon's client is admitted at an exit: by the wallet's anonymous
/// session tokens only. With no token to lead with, a session is not set up,
/// rather than sent as the wallet-signed request that names the account to
/// the exit it lands on.
fn daemon_admission(builder: WarrenClientBuilder) -> WarrenClientBuilder {
    builder.session_admission(warren_sdk::SessionAdmission::TokensOnly)
}

/// Pins the keys the app sends and follows the `/v3` anchors of the one
/// environment they name, by the SDK's rule for a client that pins its keys
/// itself ([`TrustAnchors::from_pins`]), keeping them in `anchors`: the
/// daemon's store, so a client of a later connect, or of a restarted daemon,
/// verifies under the generation an earlier one reached and still refuses a
/// `404` on a `/v3` route an earlier one verified a document from. Pins that
/// name no environment follow no anchor: that stack's documents are read
/// from the legacy routes under the pins alone.
fn follow_channel(
    builder: WarrenClientBuilder,
    server_pin: &str,
    root_pin: Option<&str>,
    anchors: Arc<dyn AnchorStore>,
) -> WarrenClientBuilder {
    builder
        .trust_anchors(&TrustAnchors::from_pins(&[server_pin], root_pin.as_slice()))
        .anchor_store(anchors)
}

/// The control-plane HTTP transport warrend's client egresses through.
///
/// On Linux it is the socket-marked transport: its TCP sockets carry the Warren
/// tunnel fwmark so the tightened `meta mark` connecting guard permits warrend's
/// OWN control-plane fetch while every other process, even root-owned, stays
/// blocked. Off Linux (macOS pf guard is still owner-uid) the bundled reqwest
/// transport is used unchanged. warrend runs as root, so `SO_MARK` succeeds.
#[cfg(target_os = "linux")]
type CpTransport = warren_sdk::api::MarkedTransport;
#[cfg(not(target_os = "linux"))]
type CpTransport = warren_sdk::api::ReqwestTransport;

/// warrend's high-level client over [`CpTransport`].
type CpClient = WarrenClient<CpTransport>;

/// Builds the control-plane transport for the current platform (marked on Linux).
fn build_cp_transport() -> Result<CpTransport, warren_sdk::api::TransportError> {
    #[cfg(target_os = "linux")]
    {
        CpTransport::marked()
    }
    #[cfg(not(target_os = "linux"))]
    {
        CpTransport::try_new()
    }
}

use cmd::{CmdRunner, SystemRunner};
use control_socket::ControlSocket;
use posture::{stop_action, StopAction, StopTrigger};
use protocol::{
    ClockSkew, ConnState, Event, Request, WireFatalCause, WirePinPolicy, WireSignedDocument,
};

/// The control socket when no path is given, where the SDK's
/// `defaultDaemonSocketPath` connects. Its directory is created root-owned, so
/// no other account can take the path first or rearrange entries under it.
const DEFAULT_SOCKET: &str = "/var/run/warrend/warrend.sock";
const MAX_FRAME: usize = 16 * 1024 * 1024;

const HELP: &str = "\
warrend - Warren SDK desktop system-VPN daemon (Mode B)

USAGE:
    warrend [SOCKET_PATH [STATE_DIR]]
                             run the daemon (default socket
                             /var/run/warrend/warrend.sock); its clients keep
                             their anchors in STATE_DIR (default
                             /var/lib/warrend on Linux, /Library/Application
                             Support/Warren on macOS), private to the daemon's
                             account (mode 0700) under directories no other
                             account can write, or the daemon refuses to start
    warrend revert           tear down any Warren network block left behind
                             (kill-switch firewall rules, lockdown block, DNS
                             override) WITHOUT needing a running daemon.
                             Run as root.
    warrend --help           print this help

The daemon fails CLOSED: if it dies unexpectedly while a session is up, the
kill-switch rules keep blocking off-tunnel traffic so nothing leaks. To get
the network back: reconnect (the next daemon start adopts or replaces the
stale rules), disconnect explicitly, or run `warrend revert` as the manual
escape. A clean stop (disconnect, SIGINT/SIGTERM) restores the network unless
lockdown mode is configured on.
";

/// The single active tunnel. Every stop ends its session at the exit first;
/// the stop paths below then decide per the shared posture matrix whether to
/// revert its routing, DNS and kill-switch (restore) or leave its rules
/// installed past the process (hold the block).
type SharedTunnel = Arc<Mutex<Option<Supervised>>>;

/// The session warrend holds: the engine's supervised TUN datapath, which
/// redials an exit that restarts and moves to another exit the connect
/// allows, with the requested exits' ids so the app is told which one
/// carries it (by position, never by key).
struct Supervised {
    handle: SupervisedTunHandle,
    exits: Vec<[u8; 16]>,
}

/// How long a stop waits for the session's end before it gives the network
/// back (or holds the block) anyway: the engine's own one-second close budget
/// plus room for its tasks to stop. An exit that is dead or silent never
/// holds the host's network longer than this.
const SESSION_END_BUDGET: std::time::Duration = std::time::Duration::from_millis(1500);

/// The end of a session's datapath, as the stop paths drive it. Abstracted so
/// the stop orchestration is unit-testable with a fake: a real
/// [`SupervisedTunHandle`] needs a privileged device.
#[allow(async_fn_in_trait)]
trait SessionEnd {
    /// Ends the session at its exit, then reverts the datapath's routing, DNS
    /// and kill switch, the kill switch last.
    async fn end_and_revert(self);
    /// Ends the session at its exit and leaves the datapath's routing, DNS
    /// and kill switch installed.
    async fn end_keeping_rules(&mut self);
}

impl SessionEnd for Supervised {
    async fn end_and_revert(self) {
        self.handle.close().await;
    }
    async fn end_keeping_rules(&mut self) {
        self.handle.end_session().await;
    }
}

/// Ends the session held in `slot`, if any, and returns whether there was
/// one. Its datapath's rules are then reverted, or kept installed past the
/// process when `keep_rules` (the block a lockdown or a vanished owner holds).
/// Bounded by [`SESSION_END_BUDGET`]: past it, a close is abandoned, which
/// drops the handle and reverts at once, and a kept block is kept as is.
async fn end_held_session<H: SessionEnd>(slot: &Mutex<Option<H>>, keep_rules: bool) -> bool {
    let held = slot.lock().expect("tunnel mutex").take();
    let Some(mut handle) = held else {
        return false;
    };
    if keep_rules {
        let _ = tokio::time::timeout(SESSION_END_BUDGET, handle.end_keeping_rules()).await;
        // The kernel-side rules outlive the process; skipping the RAII
        // teardown is exactly what keeps them.
        std::mem::forget(handle);
    } else {
        let _ = tokio::time::timeout(SESSION_END_BUDGET, handle.end_and_revert()).await;
    }
    true
}

/// A stop that is not a disconnect (a shutdown signal, the owner connection
/// gone): ends the held session as the shared posture matrix says for
/// `trigger`, and returns that posture and whether a session was held.
async fn stop_session<H: SessionEnd>(
    slot: &Mutex<Option<H>>,
    trigger: StopTrigger,
    lockdown: bool,
) -> (StopAction, bool) {
    let action = stop_action(trigger, lockdown);
    let held = end_held_session(slot, action == StopAction::HoldBlock).await;
    (action, held)
}

/// The only directories the daemon, and every tool the engine spawns on its
/// behalf, resolve programs from. The daemon runs as root and sudo passes the
/// caller's PATH through unless the host sets `secure_path` (macOS does not), so
/// an inherited PATH would let the launching account pick what root runs as
/// `pfctl`, `route`, `networksetup` or `nft`.
const DAEMON_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

/// What the daemon keeps from the environment it was launched with: sudo's
/// record of the invoking account, which names the peer allowed to drive it.
const KEPT_VARIABLES: [&str; 2] = ["SUDO_UID", "SUDO_GID"];

/// The environment the daemon runs with, derived from the one it inherited.
fn daemon_environment(
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let mut environment: Vec<(OsString, OsString)> = inherited
        .into_iter()
        .filter(|(key, _)| KEPT_VARIABLES.iter().any(|kept| key == kept))
        .collect();
    environment.push(("PATH".into(), DAEMON_PATH.into()));
    environment
}

/// Replaces the process environment with [`daemon_environment`]. Runs first in
/// `main`, while the process is still single-threaded: the environment is
/// process-global and mutating it is unsound once another thread may read it.
fn reset_environment() {
    use std::os::unix::ffi::OsStrExt;

    let environment = daemon_environment(std::env::vars_os());
    for (key, _) in std::env::vars_os() {
        // `remove_var` panics on a name it cannot express (empty, or holding
        // `=` or NUL), and no lookup by name can read such an entry anyway.
        let name = key.as_bytes();
        if name.is_empty() || name.contains(&b'=') || name.contains(&0) {
            continue;
        }
        std::env::remove_var(key);
    }
    for (key, value) in environment {
        std::env::set_var(key, value);
    }
}

fn main() -> Result<()> {
    reset_environment();
    // What root creates (the socket directory, a restored resolv.conf) gets
    // the same modes whatever umask the launcher had.
    // SAFETY: umask only swaps this process's file-creation mask.
    unsafe { libc::umask(0o022) };
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    match first.as_ref().and_then(|arg| arg.to_str()) {
        Some("--help" | "-h" | "help") => {
            print!("{HELP}");
            Ok(())
        }
        Some("revert") => run_revert(),
        _ => {
            let socket_path = first.map_or_else(|| PathBuf::from(DEFAULT_SOCKET), PathBuf::from);
            let state_path = args.next().map_or_else(
                || PathBuf::from(state_dir::DEFAULT_STATE_DIR),
                PathBuf::from,
            );
            anyhow::ensure!(
                args.next().is_none(),
                "too many arguments; see `warrend --help`"
            );
            run_daemon(socket_path, state_path)
        }
    }
}

/// The `warrend revert` manual escape: clears every Warren block this host can
/// carry and reconciles DNS, with no daemon and no session state required.
fn run_revert() -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("warrend revert: not running as root; firewall/DNS commands will likely fail");
    }
    let report = netblock::revert_network(netblock::platform_backend(), &SystemRunner)?;
    println!("engine kill-switch rules: {:?}", report.engine_block);
    println!("lockdown block: {:?}", report.lockdown_block);
    if report.dns_actions.is_empty() {
        println!("dns: clean");
    } else {
        for action in &report.dns_actions {
            println!("dns: {action}");
        }
    }
    for action in &report.routing {
        println!("routing: {action}");
    }
    println!("network restored");
    Ok(())
}

#[tokio::main]
async fn run_daemon(socket_path: PathBuf, state_path: PathBuf) -> Result<()> {
    let socket = ControlSocket::claim(&socket_path, unsafe { libc::geteuid() })?;

    // A dead predecessor's leftovers: report the held block (fail-closed, only
    // a user intent clears it) and reconcile the DNS override now, so the next
    // connect's control-plane dial can resolve names.
    let runner: Arc<dyn CmdRunner> = Arc::new(SystemRunner);
    let backend = netblock::platform_backend();
    match netblock::startup_reconcile(backend, runner.as_ref()) {
        Ok(report) => {
            if report.engine_block {
                eprintln!(
                    "warrend: a dead predecessor's kill-switch rules are installed; holding \
                     them (fail-closed). Connect to adopt, disconnect or `warrend revert` to clear."
                );
            }
            if report.lockdown_block {
                eprintln!("warrend: the lockdown block is installed; holding it.");
            }
            for action in &report.dns_actions {
                eprintln!("warrend: dns reconcile: {action}");
            }
        }
        Err(error) => eprintln!("warrend: startup reconcile failed (continuing): {error}"),
    }

    // The anchors every client of this daemon follows, and the `/v3` routes
    // they verified a document from, kept across restarts. A directory that
    // cannot hold them stops the daemon here, after the reconcile above has
    // repaired a predecessor's DNS and before the socket takes any client
    // that would read a document under a store that forgets them.
    let anchors = state_dir::claim_anchor_store(&state_path, unsafe { libc::geteuid() })?;

    let listener = socket.bind((env_id("SUDO_UID"), env_id("SUDO_GID")))?;
    eprintln!("warrend listening on {}", socket.path().display());
    let socket = Arc::new(socket);

    // The account the root daemon obeys besides root: the invoking user under
    // sudo, otherwise root itself. Filesystem permissions are a backstop, not the
    // trust boundary; every connection is checked with `peer_is_authorized`.
    let authorized_uid = env_id("SUDO_UID").unwrap_or_else(|| unsafe { libc::geteuid() });

    let tunnel: SharedTunnel = Arc::new(Mutex::new(None));
    let lockdown = Arc::new(AtomicBool::new(false));

    // A shutdown signal is a user-intended stop: restore the network unless
    // lockdown is on, in which case the installed rules are deliberately
    // leaked so the kernel keeps blocking after the process is gone.
    {
        let tunnel = Arc::clone(&tunnel);
        let lockdown = Arc::clone(&lockdown);
        let socket = Arc::clone(&socket);
        let runner = Arc::clone(&runner);
        tokio::spawn(async move {
            shutdown_signal().await;
            // The session is ended at its exit either way; under lockdown its
            // kernel-side rules are then kept, so they outlive the process.
            let (action, _) = stop_session(
                &tunnel,
                StopTrigger::DaemonShutdown,
                lockdown.load(Ordering::SeqCst),
            )
            .await;
            match action {
                StopAction::RestoreNetwork => {
                    eprintln!("warrend: shutting down, network restored");
                    // Sweep anything a predecessor left behind too; a no-op
                    // right after a clean revert.
                    if let Err(error) =
                        netblock::revert_network(netblock::platform_backend(), runner.as_ref())
                    {
                        eprintln!("warrend: shutdown sweep failed: {error}");
                    }
                }
                StopAction::HoldBlock => {
                    eprintln!("warrend: shutting down under lockdown, the block stays installed");
                }
            }
            socket.remove();
            std::process::exit(0);
        });
    }

    // One session owner at a time. Only the owner connection drives the
    // session; extra connections are refused so a rogue open/close cannot
    // revert routing and leak the owner's traffic.
    let mut has_owner = false;
    let listener = &listener;
    loop {
        let mut stream =
            next_connection(|| async move { listener.accept().await.map(|(stream, _)| stream) })
                .await;

        if !peer_is_authorized(peer_uid(&stream), authorized_uid) {
            let _ = send(&mut stream, &Event::error("privilege", "unauthorized peer")).await;
            continue;
        }

        if has_owner {
            let _ = send(
                &mut stream,
                &Event::error("privilege", "the daemon already has an active session"),
            )
            .await;
            continue;
        }
        has_owner = true;

        let tunnel = Arc::clone(&tunnel);
        let lockdown = Arc::clone(&lockdown);
        let socket = Arc::clone(&socket);
        let runner = Arc::clone(&runner);
        let anchors = Arc::clone(&anchors);
        tokio::spawn(async move {
            let revocation = RevocationWatch::engine();
            if let Err(error) = serve_connection(
                &mut stream,
                &tunnel,
                &runner,
                &lockdown,
                &revocation,
                &anchors,
            )
            .await
            {
                eprintln!("warrend: connection ended: {error}");
            }
            // The owner connection is gone. A clean disconnect already emptied
            // the slot; a live handle here means the owner vanished
            // mid-session, which must never open the network (shared matrix:
            // OwnerConnectionLost is Blocking regardless of lockdown): the
            // session is ended at its exit and the kernel rules keep holding.
            let (action, held) = stop_session(
                &tunnel,
                StopTrigger::OwnerConnectionLost,
                lockdown.load(Ordering::SeqCst),
            )
            .await;
            if held && action == StopAction::HoldBlock {
                eprintln!(
                    "warrend: owner vanished mid-session; failing CLOSED (rules stay; \
                     reconnect, or `warrend revert` to restore the network)"
                );
            }
            socket.remove();
            std::process::exit(0);
        });
    }
}

/// How long the accept loop waits after a failed `accept` before trying again,
/// so a persistent failure (a full descriptor table) cannot spin a core.
const ACCEPT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(100);

/// The next accepted connection. A failed `accept` is logged and retried: ending
/// the daemon there would drop a live session's datapath handle as the runtime
/// shuts down, a teardown no stop posture chose.
async fn next_connection<F, Fut>(mut accept: F) -> UnixStream
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<UnixStream>>,
{
    loop {
        match accept().await {
            Ok(stream) => return stream,
            Err(error) => {
                eprintln!("warrend: accepting a connection failed (still serving): {error}");
                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
            }
        }
    }
}

/// A numeric id from the environment (sudo's `SUDO_UID` / `SUDO_GID`).
fn env_id(name: &str) -> Option<u32> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
}

/// Whether a connecting peer may drive the daemon: the account that launched it,
/// or root, which controls the daemon regardless. A peer the kernel does not
/// identify is refused.
fn peer_is_authorized(peer: Option<u32>, owner: u32) -> bool {
    matches!(peer, Some(uid) if uid == owner || uid == 0)
}

/// The uid of the process on the other end of the control socket, or `None` if it
/// cannot be determined.
#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    (rc == 0).then_some(cred.uid)
}

/// The uid of the process on the other end of the control socket, or `None` if it
/// cannot be determined.
#[cfg(not(target_os = "linux"))]
fn peer_uid(stream: &UnixStream) -> Option<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    (rc == 0).then_some(uid)
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
    let mut interrupt = signal(SignalKind::interrupt()).expect("install SIGINT handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = interrupt.recv() => {}
    }
}

/// Per-connection state: the configured engine client, and the device file it
/// registers from. The tunnel itself lives in the shared slot so signals and
/// connection close can both act on it.
struct Session {
    /// Shared with a pinned session, which reads the signed exit list
    /// through it for its whole life.
    client: Option<Arc<CpClient>>,
    /// Declared after `client`, so the client that may still write the file
    /// is dropped before the file's directory goes.
    device: Option<device::DeviceFile>,
    /// Tells the app what the session's supervisor does; replaced by each
    /// connect, stopped by a disconnect.
    relay: Option<tokio::task::JoinHandle<()>>,
    /// The daemon's anchor store, which every client configured here keeps
    /// its anchors in.
    anchors: Arc<dyn AnchorStore>,
}

impl Session {
    /// A session with no client yet, whose clients keep their anchors in
    /// `anchors`.
    fn new(anchors: Arc<dyn AnchorStore>) -> Self {
        Self {
            client: None,
            device: None,
            relay: None,
            anchors,
        }
    }

    /// Stops telling the app about the session that is about to end.
    fn stop_relay(&mut self) {
        if let Some(relay) = self.relay.take() {
            relay.abort();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop_relay();
    }
}

/// How the serve loop learns that the configured client's device was revoked
/// from another device of the account (warren-core doc 115).
///
/// The engine learns a revocation from its credential refresh, every 10
/// minutes, and keeps it as a flag; the loop reads the flag every `every`
/// and tells the app once, which disconnects, forgets the device and says why.
struct RevocationWatch {
    every: std::time::Duration,
    revoked: fn(&CpClient) -> bool,
}

impl RevocationWatch {
    /// The engine's own flag, read twice a minute.
    fn engine() -> Self {
        Self {
            every: std::time::Duration::from_secs(30),
            revoked: CpClient::device_revoked,
        }
    }
}

/// The event that tells the app its device was revoked: a definitive verdict,
/// which the client reads as a terminal state.
fn revoked_event() -> Event {
    Event::Error {
        kind: "api".to_owned(),
        message: "this device was disconnected from another device of the account".to_owned(),
        clock_skew: None,
        fatal_cause: Some(WireFatalCause::DeviceRevoked),
        signed_document: None,
    }
}

async fn serve_connection(
    stream: &mut UnixStream,
    tunnel: &SharedTunnel,
    runner: &Arc<dyn CmdRunner>,
    lockdown: &Arc<AtomicBool>,
    revocation: &RevocationWatch,
    anchors: &Arc<dyn AnchorStore>,
) -> Result<()> {
    let (mut reader, mut writer) = stream.split();
    // Frames are read in their own loop and handed over a channel, because a
    // frame read cut short by the revocation tick would lose its bytes.
    let (frames_tx, mut frames) = tokio::sync::mpsc::channel::<Result<Option<Vec<u8>>>>(1);
    let read_loop = async move {
        loop {
            let frame = read_frame(&mut reader).await;
            let last = !matches!(frame, Ok(Some(_)));
            if frames_tx.send(frame).await.is_err() || last {
                break;
            }
        }
    };
    // What the session's supervisor tells the app, between requests.
    let (events_tx, mut events) = tokio::sync::mpsc::channel::<Event>(16);
    let serve_loop = async {
        let mut session = Session::new(Arc::clone(anchors));
        let mut tick = tokio::time::interval(revocation.every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut revocation_told = false;
        loop {
            tokio::select! {
                frame = frames.recv() => {
                    let Some(mut frame) = frame.transpose()?.flatten() else {
                        return Ok(());
                    };
                    // A configure frame carries the raw mnemonic; wipe the
                    // buffer as soon as it is parsed so the seed does not
                    // linger on the heap of this root process (parsing has
                    // already copied any fields it keeps).
                    let parsed = serde_json::from_slice::<Request>(&frame);
                    frame.zeroize();
                    let request: Request = match parsed {
                        Ok(request) => request,
                        Err(_) => {
                            send(&mut writer, &Event::error("tunnel", "malformed request")).await?;
                            continue;
                        }
                    };
                    // Teardown is not instantaneous (routing + pf revert):
                    // announce it so the client can hold a "draining,
                    // killswitch still up" state instead of reading the
                    // eventual Disconnected as already true.
                    if matches!(request, Request::Connect { .. } | Request::Disconnect) {
                        // The session the request replaces or ends says
                        // nothing more, queued or not.
                        session.stop_relay();
                        while events.try_recv().is_ok() {}
                    }
                    if matches!(request, Request::Disconnect) {
                        send(&mut writer, &Event::state(ConnState::Draining)).await?;
                    }
                    match handle(&mut session, tunnel, runner, lockdown, &events_tx, request).await {
                        Ok(Some(event)) | Err(event) => send(&mut writer, &event).await?,
                        Ok(None) => {}
                    }
                }
                Some(event) = events.recv() => {
                    send(&mut writer, &event).await?;
                }
                _ = tick.tick(), if !revocation_told => {
                    if session.client.as_deref().is_some_and(revocation.revoked) {
                        revocation_told = true;
                        send(&mut writer, &revoked_event()).await?;
                    }
                }
            }
        }
    };
    tokio::pin!(read_loop, serve_loop);
    let mut reading = true;
    loop {
        tokio::select! {
            result = &mut serve_loop => return result,
            () = &mut read_loop, if reading => reading = false,
        }
    }
}

/// Runs one blocking netblock step off the async runtime.
async fn run_netblock<T, F>(runner: &Arc<dyn CmdRunner>, step: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce(netblock::Backend, &dyn CmdRunner) -> Result<T> + Send + 'static,
{
    let runner = Arc::clone(runner);
    tokio::task::spawn_blocking(move || step(netblock::platform_backend(), runner.as_ref()))
        .await
        .context("join netblock task")?
}

/// The firewall side of a connect, as the orchestration needs it. Abstracted so
/// the fail-closed ordering (guard up before any teardown; the prior session
/// torn down before the new one installs its rules) is unit-testable with a fake:
/// a real [`SupervisedTunHandle`] needs a privileged device, and the collision the
/// orchestration prevents lives in that handle's RAII drop.
#[allow(async_fn_in_trait)]
trait ConnectFirewall {
    /// Whether a dead predecessor's engine kill-switch block is installed.
    async fn engine_held(&self) -> Result<bool>;
    /// Install the connecting guard: block all but loopback, DHCP and warrend's
    /// own uid, so the dial egresses while every other app stays blocked.
    async fn install_guard(&self) -> Result<()>;
    /// Drop the connecting guard once the session's engine kill-switch protects.
    async fn clear_guard(&self) -> Result<()>;
    /// Remove a dead predecessor's engine block so warrend's own root dial is not
    /// dropped by its chain.
    async fn clear_stale_engine(&self) -> Result<()>;
    /// Install the strict lockdown block (fail closed after a failed dial).
    async fn install_lockdown(&self) -> Result<()>;
    /// Restore the host network (a non-lockdown reconnect whose dial failed).
    async fn restore(&self) -> Result<()>;
}

/// Production [`ConnectFirewall`]: the real nft/pf backend via the command runner.
struct RealFirewall<'a> {
    runner: &'a Arc<dyn CmdRunner>,
}

impl ConnectFirewall for RealFirewall<'_> {
    async fn engine_held(&self) -> Result<bool> {
        run_netblock(self.runner, |b, r| b.engine_block_present(r)).await
    }
    async fn install_guard(&self) -> Result<()> {
        run_netblock(self.runner, |b, r| b.install_connecting_guard(r)).await
    }
    async fn clear_guard(&self) -> Result<()> {
        run_netblock(self.runner, |b, r| b.clear_lockdown(r).map(|_| ())).await
    }
    async fn clear_stale_engine(&self) -> Result<()> {
        run_netblock(self.runner, |b, r| b.clear_engine_block(r).map(|_| ())).await
    }
    async fn install_lockdown(&self) -> Result<()> {
        run_netblock(self.runner, |b, r| b.install_lockdown(r)).await
    }
    async fn restore(&self) -> Result<()> {
        run_netblock(self.runner, netblock::revert_network)
            .await
            .map(|_| ())
    }
}

/// Orchestrates the firewall around one connect, fail-closed at every step.
///
/// The window this closes: the old code LIFTED the whole firewall before the
/// control-plane dial (every app on the host could egress during a lockdown
/// connect), and on a replace-connect it installed the new session's rules
/// BEFORE dropping the old handle whose RAII flush targets the SAME engine
/// kill-switch table, so the old teardown wiped the successor's protection.
///
/// Both are fixed here: a connecting guard (warrend's OWN table, permitting only
/// loopback, DHCP and warrend's uid) goes up before anything is torn down, and on
/// a reconnect the prior session is dropped BEFORE the new one is brought up, so
/// the shared engine table is never flushed out from under the successor.
///
/// On success the handle is stored in `slot` and the guard is dropped (the
/// session's own engine kill-switch then protects). On failure the network is
/// held closed (lockdown or a held block) or restored (a non-lockdown reconnect,
/// now disconnected).
async fn connect_orchestrated<H, Fut>(
    slot: &Arc<Mutex<Option<H>>>,
    fw: &impl ConnectFirewall,
    lockdown: bool,
    bring_up: impl FnOnce() -> Fut,
) -> Result<(), Event>
where
    H: SessionEnd,
    Fut: std::future::Future<Output = Result<H, Event>>,
{
    let reconnect = slot.lock().expect("tunnel mutex").is_some();
    // A block already in force before this connect: a dead predecessor's engine
    // block, or lockdown mode. Only then must the dial stay protected rather than
    // running with the firewall fully open (the plain non-lockdown connect keeps
    // dialing in the open, unchanged). A reconnect always needs the guard: the
    // swap tears the live session down and must not leak in between.
    let engine_held = if reconnect {
        false
    } else {
        fw.engine_held()
            .await
            .map_err(|e| Event::error("tunnel", e.to_string()))?
    };
    let guard = reconnect || engine_held || lockdown;

    if guard {
        // Fail-closed ordering: the connecting guard goes up BEFORE any teardown,
        // so there is never an instant with the network open.
        fw.install_guard()
            .await
            .map_err(|e| Event::error("tunnel", e.to_string()))?;
    }
    if reconnect {
        // End the prior session BEFORE the new one installs its rules: both share
        // the engine's single kill-switch table, so the old RAII teardown would
        // otherwise flush the successor's protection (a leak on every reconnect).
        // The guard installed above bridges the gap. The prior session is ended
        // at its exit first, so it holds no token serial there while the new
        // one is admitted.
        end_held_session(slot, false).await;
    } else if engine_held {
        // The guard now protects, so the dead predecessor's engine block (which
        // would drop warrend's own root dial) can go.
        fw.clear_stale_engine()
            .await
            .map_err(|e| Event::error("tunnel", e.to_string()))?;
    }

    match bring_up().await {
        Ok(handle) => {
            *slot.lock().expect("tunnel mutex") = Some(handle);
            if guard {
                // The session's engine kill-switch now protects; drop the bridging
                // guard so it does not shadow the live datapath. Best-effort: a
                // failure over-blocks (fail-closed), it never opens the network.
                if let Err(error) = fw.clear_guard().await {
                    eprintln!("warrend: clearing the connecting guard failed: {error}");
                }
            }
            Ok(())
        }
        Err(event) => {
            if guard {
                let result = if lockdown || engine_held {
                    fw.install_lockdown().await
                } else {
                    // Non-lockdown reconnect: the prior session is gone, so the
                    // host is now disconnected, which under non-lockdown means the
                    // network is restored.
                    fw.restore().await
                };
                if let Err(error) = result {
                    eprintln!(
                        "warrend: fail-closed cleanup after a failed connect failed: {error}"
                    );
                }
            }
            Err(event)
        }
    }
}

/// Handles one request, returning an event to send back (or an error event).
async fn handle(
    session: &mut Session,
    tunnel: &SharedTunnel,
    runner: &Arc<dyn CmdRunner>,
    lockdown: &Arc<AtomicBool>,
    events: &tokio::sync::mpsc::Sender<Event>,
    request: Request,
) -> Result<Option<Event>, Event> {
    match request {
        Request::Configure {
            mut mnemonic,
            api_base,
            server_pubkey_pin,
            multihop_root_pin,
            daita,
            daita_machine,
            request_ipv6,
            lockdown: lockdown_requested,
            app_version,
            device_id,
            device_name,
        } => {
            let identity_result = WarrenIdentity::from_mnemonic(&mnemonic);
            // The engine keeps only the zeroized derived key; wipe our own copy
            // whether or not derivation succeeded.
            mnemonic.zeroize();
            let identity =
                identity_result.map_err(|_| Event::error("identity", "invalid mnemonic"))?;
            let mut builder = follow_channel(
                daemon_admission(WarrenClient::builder())
                    .identity(identity)
                    .api_base(api_base),
                &server_pubkey_pin,
                multihop_root_pin.as_deref(),
                Arc::clone(&session.anchors),
            );
            if request_ipv6 {
                builder = builder.request_ipv6();
            }
            if daita {
                builder = builder.daita();
                if let Some(machine) = daita_machine {
                    builder = builder.daita_machine(machine);
                }
            }
            // System-VPN obfuscation: this daemon's workspace patches quinn to the
            // WarrenGuard fork, so inject the engine's obfuscated QUIC-Initial
            // config (ClientHello split + first-datagram padding) to match
            // warren-app's anti-DPI handshake. The SDK itself stays on upstream.
            builder = builder
                .transport_config(warrenguard_transport_core::warren_transport_config_client());
            let device = match (app_version, device_id, device_name) {
                (None, None, None) => None,
                (Some(app_version), Some(device_id), Some(name)) => Some(device::DeviceRequest {
                    device_id,
                    name,
                    app_version,
                }),
                _ => {
                    return Err(Event::error(
                        "api",
                        "a device needs its identifier, its name and the app version",
                    ))
                }
            };
            let device_file = match device {
                Some(request) => {
                    let platform = device::platform_for(std::env::consts::OS).ok_or_else(|| {
                        Event::error("api", "this platform cannot register a device")
                    })?;
                    let file = device::DeviceFile::create(&std::env::temp_dir(), &request)
                        .map_err(|e| Event::error("api", e.to_string()))?;
                    builder = builder.device(file.path(), platform, request.app_version);
                    Some(file)
                }
                None => None,
            };
            let transport = build_cp_transport().map_err(|e| Event::error("api", e.to_string()))?;
            let client = builder
                .build_with_transport(transport)
                .map_err(|e| Event::error("api", e.to_string()))?;
            session.client = Some(Arc::new(client));
            session.device = device_file;
            lockdown.store(lockdown_requested, Ordering::SeqCst);
            Ok(None)
        }
        Request::Connect {
            exit_pubkey_hex,
            dns_over_tunnel,
            failover_exit_pubkeys_hex,
            pin_policy,
        } => {
            // A full TUN captures all traffic (including DNS) by construction, so
            // the flag is accepted for protocol parity but does not change the
            // datapath here.
            let _ = dns_over_tunnel;
            let client = session
                .client
                .clone()
                .ok_or_else(|| Event::error("tunnel", "configure must precede connect"))?;
            // The dial no longer LIFTS the firewall (that opened the whole host on
            // every lockdown connect). A connecting guard protects the window and,
            // on a reconnect, the prior session is torn down before the new one
            // installs its rules so the shared engine kill-switch table is not
            // flushed out from under the successor. The session is the engine's
            // supervised one: its own liveness (the in-tunnel egress probe, the
            // session's idle timeout) ends a dead session and it redials.
            let target = ConnectTarget {
                primary: exit_pubkey_hex,
                failover: failover_exit_pubkeys_hex,
                pin: pin_policy,
            };
            let fw = RealFirewall { runner };
            connect_orchestrated(tunnel, &fw, lockdown.load(Ordering::SeqCst), || {
                connect_session(client, target)
            })
            .await?;
            // From here on the supervisor speaks: the connect answers with
            // its first reading, and every change after it follows.
            let guard = tunnel.lock().expect("tunnel mutex");
            let Some(held) = guard.as_ref() else {
                return Ok(Some(Event::state(ConnState::Connected)));
            };
            let mut watches = supervision::Watches::of(&held.handle);
            let exits = held.exits.clone();
            drop(guard);
            let first = supervision::event_for(&watches.snapshot(&exits));
            session.relay = Some(tokio::spawn(supervision::relay(
                watches,
                exits,
                first.clone(),
                events.clone(),
            )));
            Ok(Some(first))
        }
        Request::Disconnect => {
            disconnect_session(tunnel, runner, lockdown.load(Ordering::SeqCst)).await?;
            Ok(Some(Event::state(ConnState::Disconnected)))
        }
    }
}

/// The owner's disconnect: ends the held session at its exit, then restores
/// the network, or under lockdown holds warrend's own block instead.
async fn disconnect_session<H: SessionEnd>(
    slot: &Mutex<Option<H>>,
    runner: &Arc<dyn CmdRunner>,
    lockdown_on: bool,
) -> Result<(), Event> {
    match stop_action(StopTrigger::UserDisconnect, lockdown_on) {
        StopAction::HoldBlock => {
            // End the session first, while the engine's kill switch still
            // holds: it lets the carrier's marked close out and nothing else,
            // whereas the lockdown block drops every packet, the close
            // included.
            let mut held = slot.lock().expect("tunnel mutex").take();
            if let Some(handle) = held.as_mut() {
                let _ = tokio::time::timeout(SESSION_END_BUDGET, handle.end_keeping_rules()).await;
            }
            // Install the standalone lockdown block BEFORE the engine
            // teardown: its artifact is warrend's own (distinct table /
            // anchor), so the engine's RAII revert cannot clear it and
            // there is no instant with the network open. On failure the
            // session's kill switch is deliberately kept: no leak beats a
            // broken disconnect, and the caller can retry.
            if let Err(e) = run_netblock(runner, |b, r| b.install_lockdown(r)).await {
                *slot.lock().expect("tunnel mutex") = held;
                return Err(Event::error(
                    "tunnel",
                    format!("lockdown block install failed, the kill switch stays: {e}"),
                ));
            }
            drop(held);
            // Normalize: with the lockdown artifact holding, a stale
            // engine block (dead predecessor) has no reason to stay.
            if let Err(error) = run_netblock(runner, |b, r| b.clear_engine_block(r)).await {
                eprintln!("warrend: stale engine block sweep failed: {error}");
            }
        }
        StopAction::RestoreNetwork => {
            end_held_session(slot, false).await;
            // Sweep whatever is left: a dead predecessor's rules, a
            // previous lockdown block, a stale DNS override. A no-op
            // right after the end reverted a live session.
            if let Err(error) = run_netblock(runner, netblock::revert_network).await {
                eprintln!("warrend: disconnect sweep failed: {error}");
            }
        }
    }
    Ok(())
}

/// The exits a connect allows, as the app named them.
struct ConnectTarget {
    primary: String,
    failover: Vec<String>,
    pin: Option<WirePinPolicy>,
}

/// Resolves the exits and brings the engine's supervised TUN datapath up, in
/// the connect's mode: one exit redialed whatever happens (an older client's
/// connect), a failover list, or one exit pinned through the signed exit list
/// (the semantics of the in-process bridge's `connect_proxy`).
async fn connect_session(
    client: Arc<CpClient>,
    target: ConnectTarget,
) -> Result<Supervised, Event> {
    let directory = client
        .fetch_multihop_directory()
        .await
        .map_err(map_sdk_error)?;
    let primary = find_exit(&directory, &target.primary)?;
    // An empty name lets macOS pick the TUN interface; on Linux warrend names
    // it, because its connecting guard names it too.
    let tun_name = if cfg!(target_os = "linux") {
        netblock::LINUX_TUN_NAME
    } else {
        ""
    };
    let mut exits = vec![primary.exit_id];
    let started = match (target.failover.is_empty(), target.pin) {
        (true, Some(policy)) => {
            let pin = warren_sdk::ExitPin::ExitId(primary.exit_id);
            let policy = match policy {
                WirePinPolicy::Strict => warren_sdk::PinPolicy::Strict,
                WirePinPolicy::Prefer => warren_sdk::PinPolicy::Prefer,
            };
            client
                .start_tun_supervised_pinned(pin, policy, tun_name)
                .await
        }
        (true, None) => {
            client
                .start_tun_supervised(&Circuit::SingleHop(primary), tun_name)
                .await
        }
        (false, _) => {
            let mut circuits = vec![Circuit::SingleHop(primary)];
            for hex in &target.failover {
                let exit = find_exit(&directory, hex)?;
                exits.push(exit.exit_id);
                circuits.push(Circuit::SingleHop(exit));
            }
            client
                .start_tun_supervised_failover(&circuits, tun_name)
                .await
        }
    };
    started
        .map(|handle| Supervised { handle, exits })
        .map_err(map_sdk_error)
}

fn find_exit(directory: &[VerifiedExit], exit_pubkey_hex: &str) -> Result<VerifiedExit, Event> {
    let target: [u8; 32] = hex::decode(exit_pubkey_hex)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| Event::error("discovery", "invalid exit id"))?;
    directory
        .iter()
        .find(|candidate| candidate.exit_ed25519_pubkey == target)
        .cloned()
        .ok_or_else(|| Event::error("discovery", "exit not in multihop directory"))
}

/// Maps an engine failure to its error event, keeping what the engine typed:
/// a clock refusal with its offset, and the engine's own fatal verdict on a
/// multihop failure. The verdict is read, never re-decided here.
fn map_sdk_error(error: SdkError) -> Event {
    // A refused `/v3` document is a verification verdict on what the API
    // served, as a bad relay-list signature is, never a failed call.
    let signed_document = match &error {
        SdkError::Api(ClientError::DocumentRefused { .. }) => Some(WireSignedDocument::Refused),
        SdkError::Api(ClientError::DocumentWithdrawn { .. }) => Some(WireSignedDocument::Withdrawn),
        _ => None,
    };
    let kind = match error {
        _ if signed_document.is_some() => "discovery",
        SdkError::Discovery(_)
        | SdkError::Selector(_)
        | SdkError::StaleRelayList
        | SdkError::RolledBackRelayList { .. }
        | SdkError::MultihopDirectory(_) => "discovery",
        SdkError::Api(_) => "api",
        _ => "tunnel",
    };
    let clock_skew = match &error {
        SdkError::Api(ClientError::ClockSkew { offset_secs }) => Some(ClockSkew {
            offset_secs: *offset_secs,
        }),
        _ => None,
    };
    let fatal_cause = match &error {
        SdkError::Multihop(multihop) => multihop
            .retryability()
            .fatal_cause()
            .map(WireFatalCause::from),
        // The engine names a tokenless dial after the device registry's
        // verdict: neither a redial nor another exit helps.
        SdkError::Api(ClientError::DeviceRevoked { .. }) => Some(WireFatalCause::DeviceRevoked),
        SdkError::Api(ClientError::DeviceLimitReached) => Some(WireFatalCause::DeviceLimit),
        // The API refuses this build's authentication for the account: only
        // an update of the app ends it.
        SdkError::Api(ClientError::UpdateRequired) => Some(WireFatalCause::UpdateRequired),
        // The account moved to another phrase: terminal, nothing is signed
        // for it again.
        SdkError::Api(ClientError::AccountClosed) => Some(WireFatalCause::AccountClosed),
        // The supervisor stopped the first session on the engine's verdict.
        SdkError::FirstSession(_) => error.retryability().fatal_cause().map(WireFatalCause::from),
        _ => None,
    };
    // A refused document's source chain can quote the unverified body, text
    // whoever forged it chose: its route alone crosses, as on the bridge.
    let message = match signed_document {
        Some(_) => error.to_string(),
        None => error_chain(&error),
    };
    Event::Error {
        kind: kind.to_owned(),
        message,
        clock_skew,
        fatal_cause,
        signed_document,
    }
}

/// Renders an error with its `#[source]` chain (system causes like a TUN open or
/// routing failure). These are OS-level reasons, not identity material.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// Reads one length-prefixed frame, or `None` at clean EOF.
async fn read_frame(stream: &mut (impl AsyncRead + Unpin)) -> Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    anyhow::ensure!(len <= MAX_FRAME, "frame too large: {len}");
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await?;
    Ok(Some(payload))
}

async fn send(stream: &mut (impl AsyncWrite + Unpin), event: &Event) -> Result<()> {
    let payload = serde_json::to_vec(event)?;
    stream
        .write_all(&(payload.len() as u32).to_be_bytes())
        .await?;
    stream.write_all(&payload).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cmd::testing::RecordingRunner;

    /// Reads one framed daemon event from `stream` as JSON.
    async fn read_event(stream: &mut UnixStream) -> serde_json::Value {
        // Bounded, so an event the daemon never sends fails the test rather
        // than hanging it.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut len_buf = [0u8; 4];
            stream.read_exact(&mut len_buf).await.expect("frame length");
            let mut payload = vec![0u8; u32::from_be_bytes(len_buf) as usize];
            stream
                .read_exact(&mut payload)
                .await
                .expect("frame payload");
            serde_json::from_slice(&payload).expect("event json")
        })
        .await
        .expect("the daemon sent no event in time")
    }

    async fn send_frame(stream: &mut UnixStream, payload: &[u8]) {
        stream
            .write_all(&(payload.len() as u32).to_be_bytes())
            .await
            .expect("frame length");
        stream.write_all(payload).await.expect("frame payload");
    }

    /// Wires a serve loop over a socketpair with a recording runner.
    fn spawn_serve(
        lockdown_preset: bool,
    ) -> (
        UnixStream,
        Arc<RecordingRunner>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        spawn_serve_watching(lockdown_preset, RevocationWatch::engine())
    }

    /// [`spawn_serve`] with the revocation watch the loop reads.
    fn spawn_serve_watching(
        lockdown_preset: bool,
        revocation: RevocationWatch,
    ) -> (
        UnixStream,
        Arc<RecordingRunner>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        spawn_serve_over(lockdown_preset, revocation, memory_anchors())
    }

    /// [`spawn_serve_watching`] over the daemon's anchor store `anchors`.
    fn spawn_serve_over(
        lockdown_preset: bool,
        revocation: RevocationWatch,
        anchors: Arc<dyn AnchorStore>,
    ) -> (
        UnixStream,
        Arc<RecordingRunner>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let (mut daemon_end, client_end) = UnixStream::pair().expect("socketpair");
        let tunnel: SharedTunnel = Arc::new(Mutex::new(None));
        let recording = Arc::new(RecordingRunner::default());
        let runner: Arc<dyn CmdRunner> = recording.clone();
        let lockdown = Arc::new(AtomicBool::new(lockdown_preset));
        let serve = tokio::spawn(async move {
            serve_connection(
                &mut daemon_end,
                &tunnel,
                &runner,
                &lockdown,
                &revocation,
                &anchors,
            )
            .await
        });
        (client_end, recording, serve)
    }

    /// An anchor store in memory, for a test that reads no `/v3` document.
    fn memory_anchors() -> Arc<dyn AnchorStore> {
        Arc::new(warren_sdk::InMemoryAnchorStore::default())
    }

    /// True when `calls` contains a firewall BLOCK-INSTALL invocation for this
    /// host's backend (nft ruleset pipe, or pf anchor load).
    fn block_install_ran(calls: &[cmd::testing::RecordedCall]) -> bool {
        calls.iter().any(|(program, args, stdin)| {
            (program == "nft" && args == &["-f", "-"] && stdin.is_some())
                || (program == "pfctl" && args.contains(&"-f".to_owned()) && stdin.is_some())
        })
    }

    /// True when `calls` contains a teardown of the ENGINE artifact for this
    /// host's backend.
    fn engine_teardown_ran(calls: &[cmd::testing::RecordedCall]) -> bool {
        calls.iter().any(|(program, args, _)| {
            (program == "nft" && args.iter().any(|a| a == netblock::ENGINE_NFT_TABLE))
                || (program == "pfctl" && args.iter().any(|a| a == netblock::ENGINE_PF_ANCHOR))
        })
    }

    /// A watch that reads every configured client revoked, at once.
    fn always_revoked() -> RevocationWatch {
        RevocationWatch {
            every: std::time::Duration::from_millis(10),
            revoked: |_| true,
        }
    }

    fn configure_frame(device: Option<(&str, &str, &str)>) -> Vec<u8> {
        let (_, mnemonic) = WarrenIdentity::generate();
        let mut request = serde_json::json!({
            "type": "configure",
            "mnemonic": mnemonic,
            "apiBase": "https://api.example.test",
            "serverPubkeyPin": "00".repeat(32),
        });
        if let Some((version, id, name)) = device {
            request["appVersion"] = version.into();
            request["deviceId"] = id.into();
            request["deviceName"] = name.into();
        }
        serde_json::to_vec(&request).expect("configure json")
    }

    #[tokio::test]
    async fn a_revoked_device_is_told_to_the_app_once() {
        let (mut client, _runner, _serve) = spawn_serve_watching(false, always_revoked());

        send_frame(&mut client, &configure_frame(None)).await;
        let event = read_event(&mut client).await;
        // Several ticks pass before the next request.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        send_frame(&mut client, br#"{"type":"disconnect"}"#).await;
        let next = read_event(&mut client).await;

        assert_eq!(event["type"], "error");
        assert_eq!(event["fatalCause"], "deviceRevoked");
        assert_eq!(
            next,
            serde_json::json!({"type": "state", "state": "draining"}),
            "the revocation is told once, not at every tick"
        );
    }

    #[tokio::test]
    async fn nothing_is_revoked_before_a_client_is_configured() {
        let (mut client, _runner, _serve) = spawn_serve_watching(false, always_revoked());

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        send_frame(&mut client, br#"{"type":"disconnect"}"#).await;

        assert_eq!(
            read_event(&mut client).await,
            serde_json::json!({"type": "state", "state": "draining"})
        );
    }

    #[tokio::test]
    async fn configure_registers_the_apps_own_device() {
        let id = String::from(warren_sdk::api::DeviceId::from_bytes([9; 16]));
        let request: Request =
            serde_json::from_slice(&configure_frame(Some(("1.2.0", &id, "quiet otter"))))
                .expect("configure");
        let mut session = Session::new(memory_anchors());

        let answer = handle(
            &mut session,
            &Arc::new(Mutex::new(None)),
            &(Arc::new(RecordingRunner::default()) as Arc<dyn CmdRunner>),
            &Arc::new(AtomicBool::new(false)),
            &tokio::sync::mpsc::channel(1).0,
            request,
        )
        .await;

        assert!(matches!(answer, Ok(None)));
        let client = session.client.as_ref().expect("configured");
        assert_eq!(client.device_id().map(String::from), Some(id));
        assert!(session.device.is_some());
    }

    #[tokio::test]
    async fn a_configure_without_a_device_registers_none() {
        let request: Request = serde_json::from_slice(&configure_frame(None)).expect("configure");
        let mut session = Session::new(memory_anchors());

        let answer = handle(
            &mut session,
            &Arc::new(Mutex::new(None)),
            &(Arc::new(RecordingRunner::default()) as Arc<dyn CmdRunner>),
            &Arc::new(AtomicBool::new(false)),
            &tokio::sync::mpsc::channel(1).0,
            request,
        )
        .await;

        assert!(matches!(answer, Ok(None)));
        assert_eq!(
            session.client.as_ref().expect("configured").device_id(),
            None
        );
        assert!(session.device.is_none());
    }

    /// Configures a fresh session pinning `server` (and `root` when given),
    /// and says whether its client follows composite anchors.
    async fn follows_anchors(server: &str, root: Option<&str>) -> bool {
        let mut frame: serde_json::Value =
            serde_json::from_slice(&configure_frame(None)).expect("json");
        frame["serverPubkeyPin"] = server.into();
        if let Some(root) = root {
            frame["multihopRootPin"] = root.into();
        }
        let request: Request = serde_json::from_value(frame).expect("configure");
        let mut session = Session::new(memory_anchors());

        let answer = handle(
            &mut session,
            &Arc::new(Mutex::new(None)),
            &(Arc::new(RecordingRunner::default()) as Arc<dyn CmdRunner>),
            &Arc::new(AtomicBool::new(false)),
            &tokio::sync::mpsc::channel(1).0,
            request,
        )
        .await;

        assert!(matches!(answer, Ok(None)));
        let client = session.client.as_ref().expect("configured");
        client.api().followed_anchors().is_some()
    }

    /// The daemon reads its channel from the app's pins by the SDK's rule
    /// (`TrustAnchors::from_pins`, tested there): the anchors of the
    /// environment both pins name, none for a server key or a root of no
    /// environment.
    #[tokio::test]
    async fn a_configure_follows_the_channel_its_pins_name() {
        use warren_sdk::product::Environment;
        let server = Environment::Beta.server_pubkeys_hex().expect("beta")[0];
        let root = Environment::Beta.multihop_root_pubkeys_hex().expect("beta")[0];
        let foreign = "ab".repeat(32);

        assert!(follows_anchors(server, None).await, "the beta server key");
        assert!(
            follows_anchors(server, Some(root)).await,
            "and the beta root"
        );
        assert!(
            !follows_anchors(&foreign, None).await,
            "a key of no environment"
        );
        assert!(
            !follows_anchors(server, Some(&foreign)).await,
            "a stack whose root is overridden signs with no anchor of this build"
        );
    }

    /// The scope beta's `/v3` marks are kept under: its server anchor.
    fn beta_scope() -> String {
        use warren_sdk::product::{Anchor, Environment};
        Environment::Beta
            .anchor_table(Anchor::ServerKey)
            .expect("beta")
            .subject()
    }

    /// A configure frame pinning beta's server key.
    fn beta_configure_frame() -> Vec<u8> {
        use warren_sdk::product::Environment;
        let mut frame: serde_json::Value =
            serde_json::from_slice(&configure_frame(None)).expect("json");
        frame["serverPubkeyPin"] = Environment::Beta.server_pubkeys_hex().expect("beta")[0].into();
        serde_json::to_vec(&frame).expect("json")
    }

    /// An anchor store that records the scopes whose marks were read.
    #[derive(Default)]
    struct ReadScopes {
        store: warren_sdk::InMemoryAnchorStore,
        read: Mutex<Vec<String>>,
    }

    impl AnchorStore for ReadScopes {
        fn load(&self, subject: &str) -> Option<warren_sdk::product::AnchorSuccessionChain> {
            self.store.load(subject)
        }
        fn store(&self, reached: &warren_sdk::product::AnchorSuccessionChain) {
            self.store.store(reached);
        }
        fn load_seen(&self, scope: &str) -> warren_sdk::api::V3Seen {
            self.read.lock().unwrap().push(scope.to_owned());
            self.store.load_seen(scope)
        }
        fn store_seen(&self, scope: &str, seen: &warren_sdk::api::V3Seen) {
            self.store.store_seen(scope, seen);
        }
    }

    #[tokio::test]
    async fn a_connection_configures_its_clients_on_the_daemons_anchor_store() {
        let anchors = Arc::new(ReadScopes::default());
        let (mut client, _runner, _serve) =
            spawn_serve_over(false, RevocationWatch::engine(), anchors.clone());

        send_frame(&mut client, &beta_configure_frame()).await;
        // Answered once the configure before it was handled.
        send_frame(&mut client, br#"{"type":"disconnect"}"#).await;
        read_event(&mut client).await;

        assert_eq!(*anchors.read.lock().unwrap(), vec![beta_scope()]);
    }

    #[tokio::test]
    async fn a_route_marked_before_a_connect_stays_marked_for_the_next_one() {
        // A route a client of an earlier connect verified a document from.
        let anchors = memory_anchors();
        let mut seen = warren_sdk::api::V3Seen::new();
        seen.restore(&["/v3/tokens/keys"]);
        anchors.store_seen(&beta_scope(), &seen);

        let request: Request = serde_json::from_slice(&beta_configure_frame()).expect("configure");
        let mut session = Session::new(anchors);
        let answer = handle(
            &mut session,
            &Arc::new(Mutex::new(None)),
            &(Arc::new(RecordingRunner::default()) as Arc<dyn CmdRunner>),
            &Arc::new(AtomicBool::new(false)),
            &tokio::sync::mpsc::channel(1).0,
            request,
        )
        .await;

        assert!(matches!(answer, Ok(None)));
        let client = session.client.as_ref().expect("configured");
        let anchors = client.api().followed_anchors().expect("beta's anchors");
        assert!(anchors.v3_seen().is_seen("/v3/tokens/keys"));
    }

    #[tokio::test]
    async fn a_configure_naming_half_a_device_is_refused() {
        let mut frame: serde_json::Value =
            serde_json::from_slice(&configure_frame(None)).expect("json");
        frame["appVersion"] = "1.2.0".into();
        let request: Request = serde_json::from_value(frame).expect("configure");
        let mut session = Session::new(memory_anchors());

        let answer = handle(
            &mut session,
            &Arc::new(Mutex::new(None)),
            &(Arc::new(RecordingRunner::default()) as Arc<dyn CmdRunner>),
            &Arc::new(AtomicBool::new(false)),
            &tokio::sync::mpsc::channel(1).0,
            request,
        )
        .await;

        let Err(event) = answer else {
            panic!("half a device was accepted");
        };
        assert_eq!(serde_json::to_value(&event).expect("json")["kind"], "api");
        assert!(session.client.is_none());
    }

    #[tokio::test]
    async fn disconnect_reports_draining_then_disconnected() {
        // The client must be able to distinguish "teardown in progress, the
        // killswitch still holds" from "the network is fully restored": a
        // single final event would read as done while routing/pf revert is
        // still running.
        let (mut client_end, _recording, serve) = spawn_serve(false);

        send_frame(&mut client_end, br#"{"type":"disconnect"}"#).await;

        let first = read_event(&mut client_end).await;
        assert_eq!(
            first,
            serde_json::json!({"type": "state", "state": "draining"}),
            "teardown must be announced before the network revert runs"
        );
        let second = read_event(&mut client_end).await;
        assert_eq!(
            second,
            serde_json::json!({"type": "state", "state": "disconnected"}),
            "disconnected is only sent once the datapath handle is dropped"
        );

        drop(client_end);
        serve
            .await
            .expect("serve task")
            .expect("clean end at client EOF");
    }

    #[tokio::test]
    async fn disconnect_without_lockdown_sweeps_stale_blocks_and_restores() {
        // A disconnect is the user intent that clears a dead predecessor's
        // held block (shared matrix: UserDisconnect without lockdown = Open).
        let (mut client_end, recording, serve) = spawn_serve(false);

        send_frame(&mut client_end, br#"{"type":"disconnect"}"#).await;
        let _draining = read_event(&mut client_end).await;
        let _disconnected = read_event(&mut client_end).await;

        let calls = recording.calls();
        assert!(
            engine_teardown_ran(&calls),
            "the stale engine block must be swept on an explicit disconnect; calls: {calls:?}"
        );
        assert!(
            !block_install_ran(&calls),
            "no block may be installed on a plain disconnect; calls: {calls:?}"
        );

        drop(client_end);
        serve.await.expect("serve task").expect("clean end");
    }

    #[tokio::test]
    async fn disconnect_under_lockdown_installs_the_block_before_reporting_disconnected() {
        // Lockdown: the network must never be open after a disconnect. The
        // standalone block is installed (own artifact, so the engine teardown
        // cannot clear it) and only then is the session torn down.
        let (mut client_end, recording, serve) = spawn_serve(true);

        send_frame(&mut client_end, br#"{"type":"disconnect"}"#).await;
        let _draining = read_event(&mut client_end).await;
        let disconnected = read_event(&mut client_end).await;
        assert_eq!(
            disconnected,
            serde_json::json!({"type": "state", "state": "disconnected"})
        );

        let calls = recording.calls();
        assert!(
            block_install_ran(&calls),
            "the lockdown block must be installed; calls: {calls:?}"
        );
        let install_pos = calls
            .iter()
            .position(|(_, args, stdin)| {
                (args == &["-f", "-"] || args.contains(&"-f".to_owned())) && stdin.is_some()
            })
            .expect("install call");
        let engine_sweep_pos = calls.iter().position(|(program, args, _)| {
            (program == "nft"
                && args.first().map(String::as_str) == Some("delete")
                && args.iter().any(|a| a == netblock::ENGINE_NFT_TABLE))
                || (program == "pfctl"
                    && args.contains(&"-F".to_owned())
                    && args.iter().any(|a| a == netblock::ENGINE_PF_ANCHOR))
        });
        if let Some(sweep) = engine_sweep_pos {
            assert!(
                install_pos < sweep,
                "the lockdown block must be up BEFORE the engine artifact is \
                 swept, else there is an open instant; calls: {calls:?}"
            );
        }

        drop(client_end);
        serve.await.expect("serve task").expect("clean end");
    }

    #[test]
    fn the_daemon_environment_keeps_only_the_sudo_invoker_and_a_fixed_path() {
        // Proxy and certificate variables would steer the root daemon's own
        // control-plane client; only sudo's record of the invoker survives.
        let inherited = [
            ("PATH", "/Users/someone/bin:/usr/bin"),
            ("SUDO_UID", "501"),
            ("SUDO_GID", "20"),
            ("HOME", "/Users/someone"),
            ("HTTPS_PROXY", "http://127.0.0.1:8080"),
            ("SSL_CERT_FILE", "/Users/someone/ca.pem"),
        ]
        .map(|(key, value)| (OsString::from(key), OsString::from(value)));

        let mut environment = daemon_environment(inherited);
        environment.sort();

        let expected = [
            ("PATH", DAEMON_PATH),
            ("SUDO_GID", "20"),
            ("SUDO_UID", "501"),
        ]
        .map(|(key, value)| (OsString::from(key), OsString::from(value)));
        assert_eq!(environment, expected);
    }

    /// Set in the child run of the environment reset test.
    const RESET_PROBE: &str = "WARREND_RESET_PROBE";

    #[test]
    fn the_reset_leaves_only_the_kept_variables_and_the_fixed_path() {
        // The reset runs in `main` while the process is single-threaded, so the
        // test runs it in a child: this same test binary, filtered to this test.
        if std::env::var_os(RESET_PROBE).is_some() {
            reset_environment();
            for (key, value) in std::env::vars_os() {
                println!("ENV {}={}", key.to_string_lossy(), value.to_string_lossy());
            }
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "tests::the_reset_leaves_only_the_kept_variables_and_the_fixed_path",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(RESET_PROBE, "1")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env("SSL_CERT_FILE", "/tmp/planted-ca.pem")
            .env("SUDO_UID", "501")
            .env_remove("SUDO_GID")
            .output()
            .expect("run the reset in a child");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut environment: Vec<&str> = stdout
            .lines()
            // libtest prints the test's name without a line break first.
            .filter_map(|line| line.split_once("ENV ").map(|(_, entry)| entry))
            .collect();
        environment.sort_unstable();
        assert_eq!(
            environment,
            [format!("PATH={DAEMON_PATH}").as_str(), "SUDO_UID=501"],
            "child stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn only_the_launching_account_or_root_may_drive_the_daemon() {
        const OWNER: u32 = 501;
        assert!(peer_is_authorized(Some(OWNER), OWNER));
        assert!(
            peer_is_authorized(Some(0), OWNER),
            "root already controls the daemon; refusing it only breaks root tooling"
        );
        assert!(!peer_is_authorized(Some(502), OWNER));
        assert!(
            !peer_is_authorized(None, OWNER),
            "a peer the kernel cannot identify is refused"
        );
    }

    #[tokio::test]
    async fn a_failed_accept_leaves_the_daemon_serving() {
        // A full descriptor table is transient. Ending the accept loop on it
        // would end the daemon and, with it, a live session's datapath.
        let (daemon_end, mut client_end) = UnixStream::pair().expect("socketpair");
        let mut script = vec![
            Ok(daemon_end),
            Err(std::io::Error::from_raw_os_error(libc::EMFILE)),
        ];

        let mut accepted = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            next_connection(|| std::future::ready(script.pop().expect("accept called again"))),
        )
        .await
        .expect("the connection after the failure is served");

        client_end.write_all(b"x").await.expect("client write");
        let mut byte = [0u8; 1];
        accepted.read_exact(&mut byte).await.expect("daemon read");
        assert_eq!(&byte, b"x");
    }

    #[tokio::test]
    async fn peer_uid_reports_the_connected_process_uid() {
        // Both ends of a socketpair belong to this process, so the peer uid the
        // daemon reads must be our own euid. A broken read would return None or a
        // different uid and let the authorization gate misfire.
        let (end, _other) = UnixStream::pair().expect("socketpair");
        let expected = unsafe { libc::geteuid() };
        assert_eq!(peer_uid(&end), Some(expected));
    }
}

/// Behavioral tests for the connect firewall orchestration. A real
/// [`SupervisedTunHandle`] needs a privileged device, so a fake session models the
/// one thing that matters for these invariants: the engine's SINGLE kill-switch
/// table, which a session's bring-up installs and its RAII drop flushes. Two
/// sessions sharing that one table is exactly the replace-connect collision, so
/// the fake reproduces it faithfully and the tests fail if the ordering fix is
/// reverted.
#[cfg(test)]
mod admission_tests {
    /// The daemon never names the wallet to an exit: with no token to lead
    /// with, its client sets up no session rather than sending the
    /// wallet-signed request.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_daemon_client_with_no_token_sends_no_setup_naming_the_wallet() {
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
        let client = super::daemon_admission(
            warren_sdk::WarrenClient::builder()
                .min_suite(warren_sdk::KemSuite::Dhkem)
                .identity(warren_sdk::identity::WarrenIdentity::from_seed(&[0x7d; 32]))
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
}

#[cfg(test)]
mod connect_orchestration_tests {
    use super::*;

    /// A shared, ordered timeline plus the two pieces of protection state.
    #[derive(Default)]
    struct Timeline {
        events: Mutex<Vec<&'static str>>,
        /// The engine's ONE kill-switch table: bring-up installs it, a session's
        /// RAII drop flushes it UNCONDITIONALLY (like `nft delete table`), which
        /// is why a successor sharing the table can be wiped by a predecessor.
        engine_table_present: AtomicBool,
        /// A warrend-owned block (connecting guard or strict lockdown) holds.
        warrend_block: AtomicBool,
    }

    impl Timeline {
        fn push(&self, e: &'static str) {
            self.events.lock().expect("events").push(e);
        }
        fn events(&self) -> Vec<&'static str> {
            self.events.lock().expect("events").clone()
        }
        /// The host is protected iff SOME block holds (the engine table or a
        /// warrend block). The whole point of the guard is that this is never
        /// false across a swap.
        fn protected(&self) -> bool {
            self.engine_table_present.load(Ordering::SeqCst)
                || self.warrend_block.load(Ordering::SeqCst)
        }
    }

    /// A fake datapath session: its bring-up installed the engine table, its drop
    /// flushes it (unconditional, mirroring the engine's `nft delete table`).
    struct FakeSession {
        tl: Arc<Timeline>,
    }

    impl Drop for FakeSession {
        fn drop(&mut self) {
            self.tl.engine_table_present.store(false, Ordering::SeqCst);
            self.tl.push("session_teardown");
        }
    }

    /// Ending the fake session at its exit only records it: the engine's end
    /// changes no rule, and its close's teardown is the drop above.
    impl SessionEnd for FakeSession {
        async fn end_and_revert(self) {
            self.tl.push("session_ended");
        }
        async fn end_keeping_rules(&mut self) {
            self.tl.push("session_ended");
        }
    }

    /// A session whose exit is dead or silent, with an end that never
    /// completes: what a stop does then is bounded by the end budget alone.
    struct SilentSession {
        tl: Arc<Timeline>,
    }

    impl Drop for SilentSession {
        fn drop(&mut self) {
            self.tl.engine_table_present.store(false, Ordering::SeqCst);
            self.tl.push("session_teardown");
        }
    }

    impl SessionEnd for SilentSession {
        async fn end_and_revert(self) {
            std::future::pending::<()>().await;
        }
        async fn end_keeping_rules(&mut self) {
            std::future::pending::<()>().await;
        }
    }

    /// A command runner that records the firewall steps on the timeline, so
    /// the order of the lockdown block and the session's end can be read.
    struct TimelineRunner {
        tl: Arc<Timeline>,
        /// Fails the block install, as an nft or pf error would.
        fail_block_install: bool,
    }

    impl CmdRunner for TimelineRunner {
        fn privileged(&self) -> bool {
            true
        }
        fn run(
            &self,
            program: &str,
            args: &[&str],
            stdin: Option<&str>,
        ) -> std::io::Result<cmd::CmdOutput> {
            let block_install = (program == "nft" && args == ["-f", "-"] && stdin.is_some())
                || (program == "pfctl" && args.contains(&"-f") && stdin.is_some());
            if block_install {
                if self.fail_block_install {
                    return Ok(cmd::testing::fail_with("install refused"));
                }
                self.tl.warrend_block.store(true, Ordering::SeqCst);
                self.tl.push("block_install");
            }
            Ok(cmd::testing::ok_with(""))
        }
    }

    fn timeline_runner(tl: &Arc<Timeline>) -> Arc<dyn CmdRunner> {
        Arc::new(TimelineRunner {
            tl: tl.clone(),
            fail_block_install: false,
        })
    }

    /// A live session in a slot: its engine table is up.
    fn live_slot(tl: &Arc<Timeline>) -> Arc<Mutex<Option<FakeSession>>> {
        tl.engine_table_present.store(true, Ordering::SeqCst);
        slot_with(Some(FakeSession { tl: tl.clone() }))
    }

    #[tokio::test]
    async fn every_stop_ends_the_session_at_its_exit_and_holds_or_restores_as_its_posture_says() {
        // A session left open at the exit keeps its token serial there for the
        // idle timeout, and the wallet's next sessions are refused as the device
        // limit once five are: every stop ends it, whatever the posture does
        // with the rules afterwards.
        for (trigger, lockdown) in [
            (StopTrigger::DaemonShutdown, false),
            (StopTrigger::DaemonShutdown, true),
            (StopTrigger::OwnerConnectionLost, false),
            (StopTrigger::OwnerConnectionLost, true),
        ] {
            let tl = Arc::new(Timeline::default());
            let slot = live_slot(&tl);

            let (action, held) = stop_session(&slot, trigger, lockdown).await;

            let events = tl.events();
            assert!(held, "{trigger:?}/{lockdown}: the live session was held");
            assert_eq!(
                events.first(),
                Some(&"session_ended"),
                "{trigger:?}/{lockdown}: the session must be ended at its exit first: {events:?}"
            );
            match action {
                StopAction::HoldBlock => assert!(
                    tl.engine_table_present.load(Ordering::SeqCst)
                        && !events.contains(&"session_teardown"),
                    "{trigger:?}/{lockdown}: a held block keeps the session's rules: {events:?}"
                ),
                StopAction::RestoreNetwork => assert_eq!(
                    events,
                    ["session_ended", "session_teardown"],
                    "{trigger:?}/{lockdown}: a restore reverts the rules after the end"
                ),
            }
            assert!(slot.lock().expect("slot").is_none());
        }
    }

    #[tokio::test]
    async fn a_disconnect_ends_the_session_at_its_exit_before_its_rules_go_and_before_a_lockdown_block(
    ) {
        // The lockdown block drops every packet, the close of the session
        // included: the session is ended while the engine's kill switch still
        // holds (it lets the carrier's marked close out), then the block goes
        // up, and only then do the session's rules go.
        for lockdown in [false, true] {
            let tl = Arc::new(Timeline::default());
            let slot = live_slot(&tl);

            disconnect_session(&slot, &timeline_runner(&tl), lockdown)
                .await
                .expect("the disconnect completes");

            let events = tl.events();
            assert!(
                at(&events, "session_ended") < at(&events, "session_teardown"),
                "lockdown {lockdown}: the session is ended at its exit before its rules go: {events:?}"
            );
            if lockdown {
                let ended = at(&events, "session_ended");
                let blocked = at(&events, "block_install");
                let reverted = at(&events, "session_teardown");
                assert!(
                    ended < blocked,
                    "the session ends before the block, which would drop its close: {events:?}"
                );
                assert!(
                    blocked < reverted,
                    "the block holds before the session's rules go: {events:?}"
                );
                assert!(
                    tl.protected(),
                    "lockdown keeps the host blocked: {events:?}"
                );
            }
            assert!(slot.lock().expect("slot").is_none());
        }
    }

    #[tokio::test]
    async fn a_lockdown_disconnect_whose_block_cannot_go_up_keeps_the_kill_switch() {
        // No block, no teardown: the session's own rules keep the host closed
        // and the caller can retry the disconnect.
        let tl = Arc::new(Timeline::default());
        let slot = live_slot(&tl);
        let runner: Arc<dyn CmdRunner> = Arc::new(TimelineRunner {
            tl: tl.clone(),
            fail_block_install: true,
        });

        let answer = disconnect_session(&slot, &runner, true).await;

        assert!(answer.is_err(), "the failed block is reported");
        let events = tl.events();
        assert!(
            !events.contains(&"session_teardown"),
            "no teardown when no block replaces the session's rules: {events:?}"
        );
        assert!(
            tl.engine_table_present.load(Ordering::SeqCst),
            "the session's kill switch must stay: {events:?}"
        );
        assert!(
            slot.lock().expect("slot").is_some(),
            "the handle stays, so a retried disconnect can still revert it"
        );
    }

    #[tokio::test]
    async fn a_reconnect_ends_the_prior_session_at_its_exit_before_the_new_one_dials() {
        // The new session may take the token serial the prior one held: the
        // prior one must be gone at its exit before the dial.
        let tl = Arc::new(Timeline::default());
        let slot = live_slot(&tl);
        let fw = FakeFirewall {
            tl: tl.clone(),
            engine_held: false,
        };
        let bring = {
            let tl = tl.clone();
            move || async move {
                tl.engine_table_present.store(true, Ordering::SeqCst);
                tl.push("new_up");
                Ok(FakeSession { tl })
            }
        };

        connect_orchestrated(&slot, &fw, false, bring)
            .await
            .expect("reconnect succeeds");

        let events = tl.events();
        assert!(
            at(&events, "guard_install") < at(&events, "session_ended")
                && at(&events, "session_ended") < at(&events, "new_up"),
            "the prior session ends at its exit under the guard, before the dial: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_silent_exit_never_holds_the_network_past_the_end_budget() {
        // A dead or silent exit never answers the close: the network is given
        // back (or the block held) within the end budget all the same.
        let tl = Arc::new(Timeline::default());
        tl.engine_table_present.store(true, Ordering::SeqCst);
        let slot = Arc::new(Mutex::new(Some(SilentSession { tl: tl.clone() })));
        let started = tokio::time::Instant::now();

        disconnect_session(&slot, &timeline_runner(&tl), false)
            .await
            .expect("the disconnect completes");

        let took = started.elapsed();
        assert!(
            took < SESSION_END_BUDGET + std::time::Duration::from_millis(500),
            "the restore waited {took:?} on a silent exit"
        );
        assert!(
            !tl.engine_table_present.load(Ordering::SeqCst),
            "the session's rules are reverted once the budget is spent: {:?}",
            tl.events()
        );

        let tl = Arc::new(Timeline::default());
        tl.engine_table_present.store(true, Ordering::SeqCst);
        let slot = Arc::new(Mutex::new(Some(SilentSession { tl: tl.clone() })));
        let started = tokio::time::Instant::now();

        stop_session(&slot, StopTrigger::DaemonShutdown, true).await;

        let took = started.elapsed();
        assert!(
            took < SESSION_END_BUDGET + std::time::Duration::from_millis(500),
            "a lockdown stop waited {took:?} on a silent exit"
        );
        assert!(
            tl.engine_table_present.load(Ordering::SeqCst),
            "a lockdown stop keeps the session's rules even when its end timed out"
        );
    }

    struct FakeFirewall {
        tl: Arc<Timeline>,
        engine_held: bool,
    }

    impl ConnectFirewall for FakeFirewall {
        async fn engine_held(&self) -> Result<bool> {
            Ok(self.engine_held)
        }
        async fn install_guard(&self) -> Result<()> {
            self.tl.warrend_block.store(true, Ordering::SeqCst);
            self.tl.push("guard_install");
            Ok(())
        }
        async fn clear_guard(&self) -> Result<()> {
            self.tl.warrend_block.store(false, Ordering::SeqCst);
            self.tl.push("guard_clear");
            Ok(())
        }
        async fn clear_stale_engine(&self) -> Result<()> {
            self.tl.engine_table_present.store(false, Ordering::SeqCst);
            self.tl.push("clear_stale_engine");
            Ok(())
        }
        async fn install_lockdown(&self) -> Result<()> {
            self.tl.warrend_block.store(true, Ordering::SeqCst);
            self.tl.push("install_lockdown");
            Ok(())
        }
        async fn restore(&self) -> Result<()> {
            self.tl.warrend_block.store(false, Ordering::SeqCst);
            self.tl.push("restore");
            Ok(())
        }
    }

    fn slot_with(session: Option<FakeSession>) -> Arc<Mutex<Option<FakeSession>>> {
        Arc::new(Mutex::new(session))
    }

    /// Index of the first occurrence of `e` in the timeline.
    fn at(events: &[&'static str], e: &str) -> usize {
        events
            .iter()
            .position(|x| *x == e)
            .unwrap_or_else(|| panic!("event {e:?} never happened in {events:?}"))
    }

    #[tokio::test]
    async fn reconnect_tears_the_prior_session_down_before_the_new_one_installs_its_rules() {
        // The replace-connect collision: the old and new sessions share the ONE
        // engine kill-switch table, so if the new rules are installed before the
        // old handle drops, the old RAII teardown flushes the successor's
        // protection. The fix drops the prior session FIRST, bridged by the guard.
        let tl = Arc::new(Timeline::default());
        // A live prior session: its engine table is up.
        tl.engine_table_present.store(true, Ordering::SeqCst);
        let slot = slot_with(Some(FakeSession { tl: tl.clone() }));
        let fw = FakeFirewall {
            tl: tl.clone(),
            engine_held: false,
        };

        let bring = {
            let tl = tl.clone();
            move || async move {
                tl.engine_table_present.store(true, Ordering::SeqCst);
                tl.push("new_up");
                Ok(FakeSession { tl })
            }
        };
        connect_orchestrated(&slot, &fw, false, bring)
            .await
            .expect("reconnect succeeds");

        let events = tl.events();
        assert!(
            at(&events, "guard_install") < at(&events, "session_teardown"),
            "the guard must be up BEFORE the prior session is torn down: {events:?}"
        );
        assert!(
            at(&events, "session_teardown") < at(&events, "new_up"),
            "the prior session must be torn down BEFORE the new one installs its \
             rules, else the old teardown flushes the successor's table: {events:?}"
        );
        assert!(
            tl.engine_table_present.load(Ordering::SeqCst),
            "the new session's kill-switch table must survive the swap (this goes \
             red if the fix is reverted to install-before-teardown): {events:?}"
        );
        assert!(
            slot.lock().expect("slot").is_some(),
            "the new session must be stored"
        );
    }

    #[tokio::test]
    async fn a_lockdown_connect_guards_the_dial_instead_of_lifting_the_firewall() {
        // Item 1: a lockdown connect must NOT open the whole host for the dial. The
        // connecting guard holds for the whole dial and is only dropped once the
        // session's own kill-switch is up, so the host is protected throughout.
        let tl = Arc::new(Timeline::default());
        let slot = slot_with(None);
        let fw = FakeFirewall {
            tl: tl.clone(),
            engine_held: false,
        };
        let bring = {
            let tl = tl.clone();
            move || async move {
                tl.engine_table_present.store(true, Ordering::SeqCst);
                tl.push("new_up");
                Ok(FakeSession { tl })
            }
        };
        connect_orchestrated(&slot, &fw, true, bring)
            .await
            .expect("connect succeeds");

        let events = tl.events();
        assert_eq!(
            events,
            ["guard_install", "new_up", "guard_clear"],
            "a lockdown connect installs the guard, dials, then drops the guard \
             once the session protects, and never lifts the firewall: {events:?}"
        );
        assert!(
            at(&events, "guard_install") < at(&events, "new_up"),
            "the guard must protect the dial window: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_lockdown_connect_holds_the_block_closed() {
        // Fail-closed: a lockdown dial that fails must leave the network blocked.
        let tl = Arc::new(Timeline::default());
        let slot = slot_with(None);
        let fw = FakeFirewall {
            tl: tl.clone(),
            engine_held: false,
        };
        let bring = || async { Err(Event::error("tunnel", "dial failed")) };
        let result = connect_orchestrated(&slot, &fw, true, bring).await;
        assert!(result.is_err(), "the failure must surface");
        assert!(
            tl.events().contains(&"install_lockdown"),
            "a failed lockdown connect must install the strict block: {:?}",
            tl.events()
        );
        assert!(
            tl.protected(),
            "the host must stay protected after a failed lockdown connect"
        );
        assert!(slot.lock().expect("slot").is_none(), "no session is stored");
    }

    #[tokio::test]
    async fn a_plain_connect_with_no_block_held_dials_in_the_open_unchanged() {
        // A plain non-lockdown connect with nothing held keeps its prior behaviour:
        // no guard, dial in the open. Installing a guard here would newly block a
        // non-lockdown user's apps during connect (a behaviour regression).
        let tl = Arc::new(Timeline::default());
        let slot = slot_with(None);
        let fw = FakeFirewall {
            tl: tl.clone(),
            engine_held: false,
        };
        let bring = {
            let tl = tl.clone();
            move || async move {
                tl.engine_table_present.store(true, Ordering::SeqCst);
                tl.push("new_up");
                Ok(FakeSession { tl })
            }
        };
        connect_orchestrated(&slot, &fw, false, bring)
            .await
            .expect("connect succeeds");
        assert_eq!(
            tl.events(),
            ["new_up"],
            "no guard is installed for a plain connect with nothing held: {:?}",
            tl.events()
        );
    }

    #[tokio::test]
    async fn a_fresh_connect_over_a_stale_engine_block_guards_then_clears_it() {
        // A dead predecessor's engine block would drop warrend's own root dial, so
        // the guard goes up first (protecting), then the stale block is cleared.
        let tl = Arc::new(Timeline::default());
        tl.engine_table_present.store(true, Ordering::SeqCst);
        let slot = slot_with(None);
        let fw = FakeFirewall {
            tl: tl.clone(),
            engine_held: true,
        };
        let bring = {
            let tl = tl.clone();
            move || async move {
                tl.engine_table_present.store(true, Ordering::SeqCst);
                tl.push("new_up");
                Ok(FakeSession { tl })
            }
        };
        connect_orchestrated(&slot, &fw, false, bring)
            .await
            .expect("connect succeeds");
        let events = tl.events();
        assert!(
            at(&events, "guard_install") < at(&events, "clear_stale_engine"),
            "the guard must be up before the stale engine block is cleared, so the \
             host is never open: {events:?}"
        );
        assert!(
            at(&events, "clear_stale_engine") < at(&events, "new_up"),
            "the stale block must be cleared before the dial (else the dial is \
             blocked by the dead chain): {events:?}"
        );
    }
}

#[cfg(test)]
mod error_mapping_tests {
    use super::*;
    use warren_sdk::transport::MultihopError;
    use warren_sdk::NoSessionTokenCause;

    #[test]
    fn a_withdrawn_v3_document_crosses_the_ipc_typed_as_discovery() {
        let event = map_sdk_error(SdkError::Api(ClientError::DocumentWithdrawn {
            route: "/v3/exits".to_owned(),
        }));

        let json = serde_json::to_value(&event).expect("event json");
        assert_eq!(json["kind"], "discovery");
        assert_eq!(json["signedDocument"], "withdrawn");
        assert!(json.get("fatalCause").is_none(), "{json}");
    }

    #[test]
    fn a_refused_v3_document_crosses_the_ipc_typed_as_discovery() {
        let event = map_sdk_error(SdkError::Api(ClientError::DocumentRefused {
            route: "/v3/exits".to_owned(),
            reason: "signature set not covered".into(),
        }));

        let json = serde_json::to_value(&event).expect("event json");
        assert_eq!(json["kind"], "discovery");
        assert_eq!(json["signedDocument"], "refused");
    }

    #[test]
    fn a_refused_v3_document_crosses_without_what_its_body_said() {
        let event = map_sdk_error(SdkError::Api(ClientError::DocumentRefused {
            route: "/v3/exits".to_owned(),
            reason: "unknown field `forged-by-the-sender`".into(),
        }));

        let json = serde_json::to_value(&event).expect("event json");
        let message = json["message"].as_str().expect("message");
        assert!(message.contains("/v3/exits"), "{message}");
        assert!(!message.contains("forged-by-the-sender"), "{message}");
    }

    #[test]
    fn a_revocation_on_dial_crosses_the_ipc_as_its_cause() {
        let event = map_sdk_error(SdkError::Api(ClientError::DeviceRevoked {
            revocation: None,
            revocation_v2: None,
        }));

        let json = serde_json::to_value(&event).expect("event json");
        assert_eq!(json["kind"], "api");
        assert_eq!(json["fatalCause"], "deviceRevoked");
    }

    #[test]
    fn an_api_that_refuses_this_build_crosses_the_ipc_as_update_required() {
        let event = map_sdk_error(SdkError::Api(ClientError::UpdateRequired));

        let json = serde_json::to_value(&event).expect("event json");
        assert_eq!(json["kind"], "api");
        assert_eq!(json["fatalCause"], "updateRequired");
    }

    #[test]
    fn an_account_that_moved_crosses_the_ipc_as_account_closed() {
        let event = map_sdk_error(SdkError::Api(ClientError::AccountClosed));

        let json = serde_json::to_value(&event).expect("event json");
        assert_eq!(json["kind"], "api");
        assert_eq!(json["fatalCause"], "accountClosed");
    }

    #[test]
    fn the_device_cap_on_dial_crosses_the_ipc_as_its_cause() {
        let event = map_sdk_error(SdkError::Api(ClientError::DeviceLimitReached));

        let json = serde_json::to_value(&event).expect("event json");
        assert_eq!(json["fatalCause"], "deviceLimit");
    }

    #[test]
    fn a_clock_refusal_crosses_the_ipc_typed_with_its_offset() {
        // As plain text it reads as a generic API failure, and the user is
        // never told the fix is the device's clock.
        let event = map_sdk_error(SdkError::Api(ClientError::ClockSkew {
            offset_secs: Some(-3_600),
        }));

        let json = serde_json::to_value(&event).expect("event json");
        assert_eq!(json["kind"], "api");
        assert_eq!(json["clockSkew"]["offsetSecs"], -3_600);
        assert!(json.get("fatalCause").is_none(), "{json}");
    }

    #[test]
    fn a_clock_refusal_without_a_date_still_crosses_typed() {
        let event = map_sdk_error(SdkError::Api(ClientError::ClockSkew { offset_secs: None }));

        let json = serde_json::to_value(&event).expect("event json");
        assert!(json["clockSkew"].is_object(), "{json}");
        assert!(json["clockSkew"]["offsetSecs"].is_null(), "{json}");
    }

    #[test]
    fn an_engine_fatal_verdict_crosses_the_ipc_with_its_cause() {
        // Every token held by the wallet's other devices: the engine calls it
        // the device limit, and a retry reproduces it.
        let event = map_sdk_error(SdkError::Multihop(MultihopError::NoSessionToken(
            NoSessionTokenCause::AllInUse,
        )));

        let json = serde_json::to_value(&event).expect("event json");
        assert_eq!(json["kind"], "tunnel");
        assert_eq!(json["fatalCause"], "deviceLimit");
        assert!(json.get("clockSkew").is_none(), "{json}");
    }

    #[test]
    fn a_failure_the_engine_calls_retryable_carries_no_fatal_cause() {
        // The engine owns the verdict: an unroutable hop on a one-shot dial is
        // retryable to it, so the daemon must not promote it to a fatal.
        let event = map_sdk_error(SdkError::Multihop(MultihopError::NoRouteToHop));

        let json = serde_json::to_value(&event).expect("event json");
        assert_eq!(json["kind"], "tunnel");
        assert!(json.get("fatalCause").is_none(), "{json}");
    }
}

/// The daemon's `/v3` marks across a restart: what a client of one daemon
/// verified, a client of the next one, over the same state directory, still
/// refuses to read from a legacy route.
#[cfg(test)]
mod restart_tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use warren_contract::product::{Anchor, Environment};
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
    use warren_sdk::{AnchorStore, SdkError, WarrenClient, WarrenClientBuilder};

    use super::{daemon_admission, follow_channel, state_dir};

    const BASE: &str = "https://api.example.test";

    /// Answers each path from a table, `404` for any other, and records every
    /// path asked.
    #[derive(Clone, Default)]
    struct Routes {
        answers: Arc<Mutex<HashMap<String, (u16, String)>>>,
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl Routes {
        fn serve(&self, path: &str, status: u16, body: impl Into<String>) {
            self.answers
                .lock()
                .unwrap()
                .insert(path.to_owned(), (status, body.into()));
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

    fn key() -> SigningKey {
        SigningKey::derive(
            &HolderSeed::from_bytes([1; 32]),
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

    /// Beta's server anchor held at `key`, under beta's subject, so its
    /// marks are kept in beta's scope: a test cannot sign under the keys
    /// beta ships. Held to the composite alone: a shipped row adds a
    /// hash-based key, far too slow to sign in a debug test, and the marks
    /// are kept the same way.
    fn beta_anchor_at(key: &SigningKey) -> FollowedAnchor {
        let subject = Environment::Beta
            .anchor_table(Anchor::ServerKey)
            .expect("beta")
            .subject();
        FollowedAnchor::new(
            TrustAnchor::new(
                subject.into_bytes(),
                1,
                vec![AnchorKey {
                    key: key.public_key().clone(),
                    purpose: KeyPurpose::Objects,
                }],
            ),
            row(),
            row(),
        )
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

    /// A client the daemon configures for an app pinning beta's server key,
    /// its anchors kept in `anchors`.
    fn beta_client(anchors: Arc<dyn AnchorStore>) -> WarrenClientBuilder {
        follow_channel(
            daemon_admission(WarrenClient::builder())
                .identity(WarrenIdentity::from_seed(&[0x5a; 32]))
                .api_base(BASE),
            Environment::Beta.server_pubkeys_hex().expect("beta")[0],
            None,
            anchors,
        )
    }

    /// The anchor store a daemon started over `dir` gives its clients.
    fn daemon_started_over(dir: &std::path::Path) -> Arc<dyn AnchorStore> {
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        match state_dir::claim_anchor_store(dir, euid) {
            Ok(anchors) => anchors,
            Err(error) => panic!("the daemon refused its state directory: {error:#}"),
        }
    }

    /// A fresh private directory for one test, removed on drop.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn a_route_marked_before_a_daemon_restart_still_refuses_its_404_after_it() {
        use std::os::unix::fs::PermissionsExt;
        let scratch =
            Scratch(std::env::temp_dir().join(format!("warrend-restart-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&scratch.0);
        std::fs::create_dir(&scratch.0).expect("scratch dir");
        std::fs::set_permissions(&scratch.0, std::fs::Permissions::from_mode(0o700))
            .expect("chmod");
        let dir = scratch.0.join("state");
        let (routes, server) = (Routes::default(), key());

        // A client of the first daemon verifies the `/v3` list.
        routes.serve("/v3/exits", 200, relay_list(&server));
        {
            let anchors = daemon_started_over(&dir);
            let followed = FollowedAnchors::new(beta_anchor_at(&server), None, anchors.clone());
            beta_client(anchors)
                .followed_anchors(followed)
                .build_with_transport(routes.clone())
                .expect("build")
                .fetch_exits()
                .await
                .expect("the /v3 list");
        }

        // The daemon restarts; the route now answers 404.
        routes.serve("/v3/exits", 404, "not found");
        let restarted = beta_client(daemon_started_over(&dir))
            .build_with_transport(routes.clone())
            .expect("build")
            .fetch_exits()
            .await;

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
    async fn a_daemon_started_over_a_damaged_marks_file_refuses_a_later_404_on_a_v3_route() {
        use std::os::unix::fs::PermissionsExt;
        let scratch =
            Scratch(std::env::temp_dir().join(format!("warrend-healed-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&scratch.0);
        std::fs::create_dir(&scratch.0).expect("scratch dir");
        std::fs::set_permissions(&scratch.0, std::fs::Permissions::from_mode(0o700))
            .expect("chmod");
        // The control: a daemon over a state directory with no marks file
        // gives a client that reads the legacy route on that 404.
        let unmarked = Routes::default();
        unmarked.serve("/v3/exits", 404, "not found");
        let _ = beta_client(daemon_started_over(&scratch.0.join("fresh")))
            .build_with_transport(unmarked.clone())
            .expect("build")
            .fetch_exits()
            .await;
        assert!(
            unmarked.asked("/v2/exits"),
            "no fallback to measure against"
        );

        let dir = scratch.0.join("state");
        std::fs::create_dir(&dir).expect("state dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        std::fs::write(dir.join(state_dir::MARKS_FILE), "not the marks").expect("damaged marks");
        let routes = Routes::default();
        routes.serve("/v3/exits", 404, "not found");

        let fetched = beta_client(daemon_started_over(&dir))
            .build_with_transport(routes.clone())
            .expect("build")
            .fetch_exits()
            .await;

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
}

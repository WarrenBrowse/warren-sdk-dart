//! What a supervised session tells the app.
//!
//! The engine supervises the system-VPN session (`SupervisedTunHandle`): it
//! redials an exit that restarts, moves to another exit the connect allows,
//! and stops on a refusal no redial heals. This module turns what the
//! supervisor publishes into IPC events, in the vocabulary an older client
//! already reads (`reconnecting`, `connected`, `draining`, an `error` with its
//! `fatalCause`), with the detail in optional fields it ignores.

use tokio::sync::{mpsc, watch};
use warren_sdk::transport::FatalCause;
use warren_sdk::{ConnectionState, EpochEnd, EpochEndCause, PinState};

use crate::protocol::{ConnState, Event, WireEpochCause, WireFatalCause, WirePinState};

/// The supervisor's watches over one session, as the relay reads them.
pub struct Watches {
    pub state: watch::Receiver<ConnectionState>,
    pub pin: watch::Receiver<PinState>,
    pub fatal: watch::Receiver<Option<FatalCause>>,
    pub epoch_end: watch::Receiver<Option<EpochEnd>>,
    pub refused: watch::Receiver<bool>,
    pub addressing: watch::Receiver<Option<warren_sdk::net::EpochAddressing>>,
}

impl Watches {
    pub fn of(handle: &warren_sdk::SupervisedTunHandle) -> Self {
        Self {
            state: handle.watch_state(),
            pin: handle.watch_pin_state(),
            fatal: handle.watch_fatal(),
            epoch_end: handle.watch_epoch_end(),
            refused: handle.watch_endpoint_refused(),
            addressing: handle.watch_addressing(),
        }
    }

    /// What the watches say now. `exits` are the requested exits' ids, in
    /// the connect's order, so the carrying one is named by its position.
    pub fn snapshot(&mut self, exits: &[[u8; 16]]) -> Snapshot {
        let exit = self
            .addressing
            .borrow_and_update()
            .map(|a| *a.epoch.exit.as_bytes());
        Snapshot {
            state: *self.state.borrow_and_update(),
            pin: *self.pin.borrow_and_update(),
            fatal: *self.fatal.borrow_and_update(),
            last_end: self.epoch_end.borrow_and_update().map(|end| end.cause),
            refused: *self.refused.borrow_and_update(),
            exit_index: exit.and_then(|id| exits.iter().position(|e| *e == id)),
        }
    }
}

/// One reading of the supervisor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Snapshot {
    pub state: ConnectionState,
    pub pin: PinState,
    pub fatal: Option<FatalCause>,
    pub last_end: Option<EpochEndCause>,
    pub refused: bool,
    pub exit_index: Option<usize>,
}

fn wire_pin(pin: PinState) -> WirePinState {
    match pin {
        PinState::OnPin => WirePinState::OnPin,
        PinState::Connecting => WirePinState::Connecting,
        PinState::PinnedLocationUnavailable => WirePinState::PinnedLocationUnavailable,
        PinState::OutsidePin => WirePinState::OutsidePin,
    }
}

fn wire_cause(cause: EpochEndCause) -> WireEpochCause {
    match cause {
        EpochEndCause::SessionClosed => WireEpochCause::SessionClosed,
        EpochEndCause::EgressDead => WireEpochCause::EgressDead,
        EpochEndCause::PathMoved => WireEpochCause::PathMoved,
        EpochEndCause::Drained => WireEpochCause::Drained,
        EpochEndCause::HostRequested => WireEpochCause::HostRequested,
        // A cause this daemon does not name yet still says the session ended.
        _ => WireEpochCause::SessionClosed,
    }
}

/// The event that says `snapshot` to the app.
pub fn event_for(snapshot: &Snapshot) -> Event {
    let pin = Some(wire_pin(snapshot.pin));
    match snapshot.state {
        ConnectionState::Connected => Event::State {
            state: ConnState::Connected,
            cause: None,
            pin,
            exit_index: snapshot.exit_index,
        },
        ConnectionState::Draining => Event::State {
            state: ConnState::Draining,
            cause: Some(WireEpochCause::Drained),
            pin,
            exit_index: None,
        },
        ConnectionState::Failed => match snapshot.fatal {
            // The engine's definitive verdict: the app shows it and stops.
            Some(cause) => Event::Error {
                kind: "tunnel".to_owned(),
                message: "the session was refused for good".to_owned(),
                clock_skew: None,
                fatal_cause: Some(WireFatalCause::from(cause)),
                signed_document: None,
            },
            None => Event::state(ConnState::Failed),
        },
        // Reconnecting, a first dial again, and any state this daemon does
        // not name yet: no session, the kill switch holding.
        _ => Event::State {
            state: ConnState::Reconnecting,
            cause: if snapshot.refused {
                Some(WireEpochCause::EndpointRefused)
            } else {
                snapshot.last_end.map(wire_cause)
            },
            pin,
            exit_index: None,
        },
    }
}

/// How long the relay lets the supervisor's watches settle after a change.
const SETTLE: std::time::Duration = std::time::Duration::from_millis(20);

/// Sends the app every change of the supervisor's reading, starting after
/// `told` (what the connect already answered), until the supervisor is gone
/// or the app's connection is.
pub async fn relay(
    mut watches: Watches,
    exits: Vec<[u8; 16]>,
    mut told: Event,
    events: mpsc::Sender<Event>,
) {
    loop {
        let event = event_for(&watches.snapshot(&exits));
        if event != told {
            if events.send(event.clone()).await.is_err() {
                return;
            }
            told = event;
        }
        let gone = tokio::select! {
            changed = watches.state.changed() => changed.is_err(),
            changed = watches.pin.changed() => changed.is_err(),
            changed = watches.fatal.changed() => changed.is_err(),
            changed = watches.epoch_end.changed() => changed.is_err(),
            changed = watches.refused.changed() => changed.is_err(),
            changed = watches.addressing.changed() => changed.is_err(),
        };
        // The supervisor publishes a transition on several watches one after
        // the other (the state, then the pin state that follows it): read
        // them once they settled, so the app is told one change, not its
        // halves.
        tokio::time::sleep(SETTLE).await;
        if gone {
            // One last reading: the supervisor may have stopped on a verdict.
            let event = event_for(&watches.snapshot(&exits));
            if event != told {
                let _ = events.send(event).await;
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(state: ConnectionState) -> Snapshot {
        Snapshot {
            state,
            pin: PinState::OnPin,
            fatal: None,
            last_end: None,
            refused: false,
            exit_index: None,
        }
    }

    #[test]
    fn a_session_that_ends_reads_reconnecting_with_its_cause() {
        let event = event_for(&Snapshot {
            last_end: Some(EpochEndCause::SessionClosed),
            pin: PinState::Connecting,
            ..snapshot(ConnectionState::Reconnecting)
        });
        assert_eq!(
            serde_json::to_string(&event).unwrap(),
            r#"{"type":"state","state":"reconnecting","cause":"sessionClosed","pin":"connecting"}"#
        );
    }

    #[test]
    fn a_withdrawn_pin_reads_reconnecting_with_the_pin_state() {
        let event = event_for(&Snapshot {
            pin: PinState::PinnedLocationUnavailable,
            ..snapshot(ConnectionState::Reconnecting)
        });
        assert!(matches!(
            event,
            Event::State {
                state: ConnState::Reconnecting,
                pin: Some(WirePinState::PinnedLocationUnavailable),
                ..
            }
        ));
    }

    #[test]
    fn a_session_back_names_the_requested_exit_that_carries_it() {
        let event = event_for(&Snapshot {
            exit_index: Some(1),
            pin: PinState::OnPin,
            ..snapshot(ConnectionState::Connected)
        });
        assert_eq!(
            serde_json::to_string(&event).unwrap(),
            r#"{"type":"state","state":"connected","pin":"onPin","exitIndex":1}"#
        );
    }

    /// A refusal no redial heals reaches the app as the engine typed it,
    /// which the Dart client reads as a terminal failure.
    #[test]
    fn a_fatal_stop_reads_as_an_error_with_its_cause() {
        let event = event_for(&Snapshot {
            fatal: Some(FatalCause::DeviceLimit),
            ..snapshot(ConnectionState::Failed)
        });
        assert!(matches!(
            event,
            Event::Error {
                fatal_cause: Some(WireFatalCause::DeviceLimit),
                ..
            }
        ));
    }

    /// macOS: every candidate left leaves by another endpoint than the host
    /// escape's, so none can be dialed; the app is told, never left on a
    /// silent redial.
    #[test]
    fn a_dial_the_escape_refused_reads_as_its_own_cause() {
        let event = event_for(&Snapshot {
            refused: true,
            last_end: Some(EpochEndCause::SessionClosed),
            ..snapshot(ConnectionState::Reconnecting)
        });
        assert!(matches!(
            event,
            Event::State {
                cause: Some(WireEpochCause::EndpointRefused),
                ..
            }
        ));
    }

    async fn next(rx: &mut mpsc::Receiver<Event>) -> Event {
        tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("told within the second")
            .expect("an event")
    }

    struct Senders {
        state: watch::Sender<ConnectionState>,
        fatal: watch::Sender<Option<FatalCause>>,
        epoch_end: watch::Sender<Option<EpochEnd>>,
        _pin: watch::Sender<PinState>,
        _refused: watch::Sender<bool>,
        _addressing: watch::Sender<Option<warren_sdk::net::EpochAddressing>>,
    }

    fn watches() -> (Watches, Senders) {
        let (state, state_rx) = watch::channel(ConnectionState::Connected);
        let (pin, pin_rx) = watch::channel(PinState::OnPin);
        let (fatal, fatal_rx) = watch::channel(None);
        let (epoch_end, epoch_end_rx) = watch::channel(None);
        let (refused, refused_rx) = watch::channel(false);
        let (addressing, addressing_rx) = watch::channel(None);
        (
            Watches {
                state: state_rx,
                pin: pin_rx,
                fatal: fatal_rx,
                epoch_end: epoch_end_rx,
                refused: refused_rx,
                addressing: addressing_rx,
            },
            Senders {
                state,
                fatal,
                epoch_end,
                _pin: pin,
                _refused: refused,
                _addressing: addressing,
            },
        )
    }

    /// The relay tells the app each change as the supervisor publishes it:
    /// the end of a session, its return, then a fatal stop, at once.
    #[tokio::test]
    async fn the_relay_tells_each_change_as_it_is_published() {
        let (watches, senders) = watches();
        let (tx, mut rx) = mpsc::channel(8);
        let told = event_for(&snapshot(ConnectionState::Connected));
        let relay = tokio::spawn(relay(watches, Vec::new(), told, tx));
        senders
            .epoch_end
            .send_replace(Some(EpochEnd::new(EpochEndCause::SessionClosed, None, 30)));
        senders.state.send_replace(ConnectionState::Reconnecting);
        let lost = next(&mut rx).await;
        assert!(
            matches!(
                lost,
                Event::State {
                    state: ConnState::Reconnecting,
                    cause: Some(WireEpochCause::SessionClosed),
                    ..
                }
            ),
            "{lost:?}"
        );
        senders.state.send_replace(ConnectionState::Connected);
        assert!(matches!(
            next(&mut rx).await,
            Event::State {
                state: ConnState::Connected,
                ..
            }
        ));
        senders.fatal.send_replace(Some(FatalCause::NotAuthorized));
        senders.state.send_replace(ConnectionState::Failed);
        drop(senders);
        let mut last = next(&mut rx).await;
        // A reading taken between the two sends may come first.
        if !matches!(last, Event::Error { .. }) {
            last = next(&mut rx).await;
        }
        assert!(matches!(
            last,
            Event::Error {
                fatal_cause: Some(WireFatalCause::NotAuthorized),
                ..
            }
        ));
        relay.await.expect("the relay ends with the supervisor");
    }
}

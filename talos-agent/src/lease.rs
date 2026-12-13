//! Heartbeat lease for joint control: one client at a time may command joints,
//! and only while it keeps heartbeating. Time is passed in so tests need no clock.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::router::ClientId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseError {
    /// Another client's lease is live (or lapsed and not yet released).
    HeldByOther,
    /// This client has no live lease.
    NoSession,
    /// This client's lease lapsed; carries what the agent did about it.
    Expired(String),
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HeldByOther => write!(f, "joint control is held by another client"),
            Self::NoSession => write!(f, "no live control session; send StartControlSession"),
            Self::Expired(outcome) => write!(f, "control session expired: {outcome}"),
        }
    }
}

#[derive(Debug)]
pub struct ControlLease {
    window: Duration,
    /// Owner and the instant its lease lapses.
    owner: Option<(ClientId, Instant)>,
    /// Outcome of a lapsed lease, reported on the owner's next control request.
    expired: HashMap<ClientId, String>,
}

impl ControlLease {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            owner: None,
            expired: HashMap::new(),
        }
    }

    pub fn window(&self) -> Duration {
        self.window
    }

    /// Take or renew the lease. A lapsed lease still blocks others until
    /// [`Self::take_expired`] releases it, so its hold is never skipped.
    pub fn start(&mut self, client: ClientId, now: Instant) -> Result<(), LeaseError> {
        match self.owner {
            Some((owner, _)) if owner != client => Err(LeaseError::HeldByOther),
            Some((_, expires)) if now >= expires => Err(lapsed()),
            _ => {
                self.expired.remove(&client);
                self.owner = Some((client, now + self.window));
                Ok(())
            }
        }
    }

    pub fn heartbeat(&mut self, client: ClientId, now: Instant) -> Result<(), LeaseError> {
        self.check(client, now)?;
        self.owner = Some((client, now + self.window));
        Ok(())
    }

    /// Whether `client` may command joints right now.
    pub fn check(&mut self, client: ClientId, now: Instant) -> Result<(), LeaseError> {
        match self.owner {
            Some((owner, expires)) if owner == client && now < expires => Ok(()),
            Some((owner, _)) if owner == client => Err(lapsed()),
            Some(_) => Err(LeaseError::HeldByOther),
            None => Err(self
                .expired
                .remove(&client)
                .map_or(LeaseError::NoSession, LeaseError::Expired)),
        }
    }

    /// Release a lapsed lease and return its owner, who now needs a hold.
    pub fn take_expired(&mut self, now: Instant) -> Option<ClientId> {
        match self.owner {
            Some((owner, expires)) if now >= expires => {
                self.owner = None;
                Some(owner)
            }
            _ => None,
        }
    }

    /// Record what was done about `client`'s lapsed lease, for its next request.
    pub fn note_expired(&mut self, client: ClientId, outcome: String) {
        self.expired.insert(client, outcome);
    }

    /// Drop `client`'s state; true if it owned the lease, which now needs a hold.
    pub fn disconnect(&mut self, client: ClientId) -> bool {
        self.expired.remove(&client);
        if self.owner.is_some_and(|(owner, _)| owner == client) {
            self.owner = None;
            true
        } else {
            false
        }
    }
}

/// The lease lapsed but the monitor hasn't released it and held the joints yet.
fn lapsed() -> LeaseError {
    LeaseError::Expired("hold pending".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_millis(500);

    #[test]
    fn commands_need_a_live_session() {
        let mut lease = ControlLease::new(WINDOW);
        let t0 = Instant::now();
        assert_eq!(lease.check(1, t0), Err(LeaseError::NoSession));
        assert_eq!(lease.heartbeat(1, t0), Err(LeaseError::NoSession));

        lease.start(1, t0).unwrap();
        assert_eq!(lease.check(1, t0 + WINDOW / 2), Ok(()));
    }

    #[test]
    fn heartbeats_keep_the_lease_alive() {
        let mut lease = ControlLease::new(WINDOW);
        let t0 = Instant::now();
        lease.start(1, t0).unwrap();
        let mut now = t0;
        for _ in 0..10 {
            now += WINDOW / 2;
            lease.heartbeat(1, now).unwrap();
            assert_eq!(lease.take_expired(now), None);
        }
        assert_eq!(lease.check(1, now + WINDOW / 2), Ok(()));
    }

    #[test]
    fn lease_expires_without_heartbeats() {
        let mut lease = ControlLease::new(WINDOW);
        let t0 = Instant::now();
        lease.start(1, t0).unwrap();

        let late = t0 + WINDOW;
        assert_eq!(lease.take_expired(late - Duration::from_millis(1)), None);
        assert!(matches!(lease.check(1, late), Err(LeaseError::Expired(_))));
        assert!(matches!(
            lease.heartbeat(1, late),
            Err(LeaseError::Expired(_))
        ));

        assert_eq!(lease.take_expired(late), Some(1));
        lease.note_expired(1, "hold published".into());
        assert_eq!(
            lease.heartbeat(1, late),
            Err(LeaseError::Expired("hold published".into()))
        );
        // Reported once; afterwards it's an ordinary missing session.
        assert_eq!(lease.check(1, late), Err(LeaseError::NoSession));
        // The client may start a fresh session.
        lease.start(1, late).unwrap();
        assert_eq!(lease.check(1, late), Ok(()));
    }

    #[test]
    fn second_client_is_refused_while_the_lease_is_live() {
        let mut lease = ControlLease::new(WINDOW);
        let t0 = Instant::now();
        lease.start(1, t0).unwrap();

        assert_eq!(lease.start(2, t0), Err(LeaseError::HeldByOther));
        assert_eq!(lease.check(2, t0), Err(LeaseError::HeldByOther));
        assert_eq!(lease.heartbeat(2, t0), Err(LeaseError::HeldByOther));
        // A refused client doesn't disturb the owner.
        assert_eq!(lease.check(1, t0), Ok(()));
        assert!(!lease.disconnect(2));
        assert_eq!(lease.check(1, t0), Ok(()));
    }

    #[test]
    fn lapsed_lease_blocks_others_until_released() {
        let mut lease = ControlLease::new(WINDOW);
        let t0 = Instant::now();
        lease.start(1, t0).unwrap();

        let late = t0 + WINDOW;
        assert_eq!(lease.start(2, late), Err(LeaseError::HeldByOther));
        assert_eq!(lease.take_expired(late), Some(1));
        lease.start(2, late).unwrap();
        assert_eq!(lease.check(2, late), Ok(()));
    }

    #[test]
    fn disconnect_releases_the_owner_only() {
        let mut lease = ControlLease::new(WINDOW);
        let t0 = Instant::now();
        lease.start(1, t0).unwrap();
        assert!(lease.disconnect(1));
        assert!(!lease.disconnect(1));
        lease.start(2, t0).unwrap();
    }
}

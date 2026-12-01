//! Single-owner focus arbiter for a multi-link daemon.
//! Link-local `SessionState` decides whether a link may hand off; the arbiter
//! is the one place that decides which link owns the global input slot.

use limina_proto::PeerId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArbiterError {
    Busy,
    NoPending,
    PendingMismatch,
    NotOwner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pending {
    pub peer: PeerId,
    pub seq: u32,
}

#[derive(Debug, Default)]
pub struct FocusArbiter {
    owner: Option<PeerId>,
    pending: Option<Pending>,
}

impl FocusArbiter {
    pub const fn new() -> Self {
        Self {
            owner: None,
            pending: None,
        }
    }

    pub const fn owner(&self) -> Option<PeerId> {
        self.owner
    }

    pub const fn pending(&self) -> Option<Pending> {
        self.pending
    }

    pub fn begin(&mut self, peer: PeerId, seq: u32) -> Result<(), ArbiterError> {
        if self.owner.is_some() || self.pending.is_some() || seq == 0 {
            return Err(ArbiterError::Busy);
        }
        self.pending = Some(Pending { peer, seq });
        Ok(())
    }

    pub fn grant(&mut self, peer: PeerId, seq: u32) -> Result<(), ArbiterError> {
        let pending = self.pending.ok_or(ArbiterError::NoPending)?;
        if pending.peer != peer || pending.seq != seq {
            return Err(ArbiterError::PendingMismatch);
        }
        if self.owner.is_some() {
            return Err(ArbiterError::Busy);
        }
        self.pending = None;
        self.owner = Some(peer);
        Ok(())
    }

    pub fn acquire(&mut self, peer: PeerId) -> Result<(), ArbiterError> {
        if self.owner.is_some() && self.owner != Some(peer) {
            return Err(ArbiterError::Busy);
        }
        self.pending = None;
        self.owner = Some(peer);
        Ok(())
    }

    pub fn release(&mut self, peer: PeerId) -> Result<(), ArbiterError> {
        if self.owner != Some(peer) {
            return Err(ArbiterError::NotOwner);
        }
        self.owner = None;
        self.pending = None;
        Ok(())
    }

    /// Owner loss, timeout, or policy release. Pending handoffs are cancelled too.
    pub fn force_release(&mut self) {
        self.owner = None;
        self.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(value: u8) -> PeerId {
        PeerId([value; 16])
    }

    #[test]
    fn only_one_owner_and_one_pending() {
        let mut arbiter = FocusArbiter::new();
        arbiter.begin(peer(1), 7).expect("begin");
        assert_eq!(arbiter.begin(peer(2), 8), Err(ArbiterError::Busy));
        assert_eq!(
            arbiter.grant(peer(2), 8),
            Err(ArbiterError::PendingMismatch)
        );
        arbiter.grant(peer(1), 7).expect("grant");
        assert_eq!(arbiter.owner(), Some(peer(1)));
        assert_eq!(arbiter.acquire(peer(2)), Err(ArbiterError::Busy));
        assert_eq!(arbiter.release(peer(2)), Err(ArbiterError::NotOwner));
        arbiter.release(peer(1)).expect("release");
        arbiter.acquire(peer(2)).expect("reacquire");
        assert_eq!(arbiter.owner(), Some(peer(2)));
    }

    #[test]
    fn force_release_cancels_pending() {
        let mut arbiter = FocusArbiter::new();
        arbiter.begin(peer(3), 9).expect("begin");
        arbiter.force_release();
        assert_eq!(arbiter.owner(), None);
        assert_eq!(arbiter.pending(), None);
        assert_eq!(arbiter.grant(peer(3), 9), Err(ArbiterError::NoPending));
    }
}

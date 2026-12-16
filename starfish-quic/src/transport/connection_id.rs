//! Connection ID management (RFC 9000 §5.1).
//!
//! Each QUIC connection has one or more connection IDs. Peers can issue new
//! CIDs and retire old ones to support connection migration and linkability
//! resistance. Issuing and retirement are fallible at QUIC's numeric and
//! protocol limits: local retirement validates the largest advertised sequence
//! and carrying-packet DCID, while peer retirement keeps bounded pending,
//! sparse, and recent identity state. Stateless-reset token lookup compares all
//! known tokens without data-dependent short-circuiting.

use crate::error::{QuicError, TransportErrorCode};
use crate::packet::{self, ConnectionId};
use std::collections::{BTreeMap, BTreeSet};
use subtle::{Choice, ConstantTimeEq};

/// Extra retired-CID slots above RFC 9000 section 5.1.2's two-times floor.
///
/// The slack admits a short burst of legal CID rotations before the send path
/// has a chance to materialize their RETIRE_CONNECTION_ID frames.
const PEER_CID_RETIREMENT_SLACK: u64 = 16;

/// A connection ID with its sequence number and stateless reset token.
#[derive(Debug, Clone)]
pub struct IssuedConnectionId {
    pub sequence_number: u64,
    pub cid: ConnectionId,
    pub stateless_reset_token: Option<[u8; 16]>,
    pub retired: bool,
    pub advertised_to_peer: bool,
}

#[derive(Debug, Clone)]
struct RetiredPeerCidIdentity {
    cid: ConnectionId,
    stateless_reset_token: Option<[u8; 16]>,
}

impl From<&IssuedConnectionId> for RetiredPeerCidIdentity {
    fn from(entry: &IssuedConnectionId) -> Self {
        Self {
            cid: entry.cid.clone(),
            stateless_reset_token: entry.stateless_reset_token,
        }
    }
}

/// Manages the set of connection IDs for one side of the connection.
#[derive(Debug)]
pub struct ConnectionIdManager {
    /// CIDs issued by us (local) for the peer to use as DCID.
    issued: Vec<IssuedConnectionId>,
    /// CIDs issued by the peer for us to use as DCID.
    peer: Vec<IssuedConnectionId>,
    /// The active CID we use as DCID when sending.
    active_peer_cid_index: usize,
    /// Next sequence number for issuing new CIDs.
    next_sequence: u64,
    /// Largest local CID sequence whose NEW_CONNECTION_ID frame was sent.
    largest_advertised_local_sequence: u64,
    /// Local CID sequences already materialized in the pending frame queue.
    queued_local_cid_sequences: BTreeSet<u64>,
    /// The CID length we use.
    cid_len: u8,
    /// Largest Retire Prior To value received from the peer.
    max_peer_retire_prior_to: u64,
    /// Peer CID identities whose RETIRE_CONNECTION_ID frame is queued.
    queued_peer_retirement_identities: BTreeMap<u64, RetiredPeerCidIdentity>,
    /// Contiguous prefix of peer CID sequences for which retirement was sent.
    retired_peer_sequence_prefix: Option<u64>,
    /// Sent peer-CID retirements above the contiguous prefix, with identity.
    sparse_retired_peer_identities: BTreeMap<u64, RetiredPeerCidIdentity>,
    /// Recent identities compacted into the contiguous sent prefix.
    recent_retired_peer_identities: BTreeMap<u64, RetiredPeerCidIdentity>,
    /// Active-CID limit advertised in our local transport parameters.
    local_active_connection_id_limit: u64,
    /// Bound derived once from our advertised active_connection_id_limit.
    pending_peer_cid_retirement_limit: u64,
    /// Per-tier bound for retained peer-CID retirement identities.
    retired_peer_identity_limit: usize,
}

impl ConnectionIdManager {
    fn prune_retired_local_cids(&mut self) {
        self.issued.retain(|entry| !entry.retired);
        let issued = &self.issued;
        self.queued_local_cid_sequences.retain(|sequence| {
            issued
                .iter()
                .any(|entry| entry.sequence_number == *sequence)
        });
    }

    fn retire_peer_cids_below(&mut self, retire_prior_to: u64) {
        for entry in &mut self.peer {
            if entry.sequence_number < retire_prior_to {
                entry.retired = true;
            }
        }
    }

    fn rotate_away_from_retired_active_peer_cid(&mut self) {
        if self.peer[self.active_peer_cid_index].retired {
            if let Some(new_index) = self.peer.iter().position(|entry| !entry.retired) {
                self.active_peer_cid_index = new_index;
            }
        }
    }

    fn pending_peer_cid_retirement_count(&self) -> u64 {
        u64::try_from(
            self.peer.iter().filter(|entry| entry.retired).count()
                + self.queued_peer_retirement_identities.len(),
        )
        .unwrap_or(u64::MAX)
    }

    fn peer_cid_retirement_was_sent(&self, sequence_number: u64) -> bool {
        self.retired_peer_sequence_prefix
            .is_some_and(|prefix| sequence_number <= prefix)
            || self
                .sparse_retired_peer_identities
                .contains_key(&sequence_number)
    }

    fn pending_peer_cid_retirement_limit(active_connection_id_limit: u64) -> u64 {
        active_connection_id_limit
            .saturating_mul(2)
            .saturating_add(PEER_CID_RETIREMENT_SLACK)
            .max(2)
    }

    fn sent_peer_cid_identity(&self, sequence_number: u64) -> Option<&RetiredPeerCidIdentity> {
        self.sparse_retired_peer_identities
            .get(&sequence_number)
            .or_else(|| self.recent_retired_peer_identities.get(&sequence_number))
    }

    fn validate_peer_cid_identity(
        sequence_number: u64,
        existing: &RetiredPeerCidIdentity,
        cid: &ConnectionId,
        stateless_reset_token: [u8; 16],
    ) -> Result<(), QuicError> {
        if existing.cid == *cid && existing.stateless_reset_token == Some(stateless_reset_token) {
            return Ok(());
        }

        Err(QuicError::Transport(
            TransportErrorCode::ProtocolViolation,
            format!("NEW_CONNECTION_ID sequence {sequence_number} conflicts with existing CID"),
        ))
    }

    /// Promote a queued RETIRE_CONNECTION_ID into sent replay history.
    pub fn record_peer_cid_retirement_sent(&mut self, sequence_number: u64) {
        if self.peer_cid_retirement_was_sent(sequence_number) {
            return;
        }

        let Some(identity) = self
            .queued_peer_retirement_identities
            .remove(&sequence_number)
        else {
            return;
        };
        self.sparse_retired_peer_identities
            .insert(sequence_number, identity);
        let mut next = self
            .retired_peer_sequence_prefix
            .map_or(0, |prefix| prefix.saturating_add(1));
        // RFC 9000 requires monotonically increasing peer sequence numbers.
        // A broken peer can leave a permanent gap; the sparse tier is bounded
        // and closes the connection rather than growing without limit.
        while let Some(identity) = self.sparse_retired_peer_identities.remove(&next) {
            self.retired_peer_sequence_prefix = Some(next);
            self.recent_retired_peer_identities.insert(next, identity);
            while self.recent_retired_peer_identities.len() > self.retired_peer_identity_limit {
                self.recent_retired_peer_identities.pop_first();
            }
            let Some(successor) = next.checked_add(1) else {
                break;
            };
            next = successor;
        }
    }

    #[cfg(test)]
    pub fn new(initial_local_cid: ConnectionId, initial_peer_cid: ConnectionId) -> Self {
        Self::new_with_active_connection_id_limit(initial_local_cid, initial_peer_cid, 2)
    }

    /// Create a manager using the active-CID limit advertised to the peer.
    pub fn new_with_active_connection_id_limit(
        initial_local_cid: ConnectionId,
        initial_peer_cid: ConnectionId,
        active_connection_id_limit: u64,
    ) -> Self {
        let cid_len = initial_local_cid.len() as u8;
        let pending_peer_cid_retirement_limit =
            Self::pending_peer_cid_retirement_limit(active_connection_id_limit);
        Self {
            issued: vec![IssuedConnectionId {
                sequence_number: 0,
                cid: initial_local_cid,
                stateless_reset_token: None,
                retired: false,
                advertised_to_peer: true,
            }],
            peer: vec![IssuedConnectionId {
                sequence_number: 0,
                cid: initial_peer_cid,
                stateless_reset_token: None,
                retired: false,
                advertised_to_peer: true,
            }],
            active_peer_cid_index: 0,
            next_sequence: 1,
            largest_advertised_local_sequence: 0,
            queued_local_cid_sequences: BTreeSet::new(),
            cid_len,
            max_peer_retire_prior_to: 0,
            queued_peer_retirement_identities: BTreeMap::new(),
            retired_peer_sequence_prefix: None,
            sparse_retired_peer_identities: BTreeMap::new(),
            recent_retired_peer_identities: BTreeMap::new(),
            local_active_connection_id_limit: active_connection_id_limit,
            pending_peer_cid_retirement_limit,
            retired_peer_identity_limit: usize::try_from(pending_peer_cid_retirement_limit)
                .unwrap_or(usize::MAX),
        }
    }

    /// Issue a new local CID for the peer to use.
    pub fn issue_new_cid(&mut self) -> Result<IssuedConnectionId, QuicError> {
        if self.next_sequence > packet::MAX_VARINT {
            return Err(QuicError::Transport(
                TransportErrorCode::InternalError,
                "exhausted QUIC connection ID sequence numbers".into(),
            ));
        }
        let next_sequence = self.next_sequence.checked_add(1).ok_or_else(|| {
            QuicError::Transport(
                TransportErrorCode::InternalError,
                "connection ID sequence number overflow".into(),
            )
        })?;

        let cid = ConnectionId::generate(self.cid_len);
        let mut token = [0u8; 16];
        use rand::Rng;
        rand::rng().fill(&mut token);

        let entry = IssuedConnectionId {
            sequence_number: self.next_sequence,
            cid,
            stateless_reset_token: Some(token),
            retired: false,
            advertised_to_peer: false,
        };
        self.next_sequence = next_sequence;
        self.issued.push(entry.clone());
        Ok(entry)
    }

    /// Register a CID received from the peer (via NEW_CONNECTION_ID frame).
    pub fn add_peer_cid(
        &mut self,
        sequence_number: u64,
        cid: ConnectionId,
        stateless_reset_token: [u8; 16],
        retire_prior_to: u64,
    ) -> Result<(), QuicError> {
        let retire_prior_to = self.max_peer_retire_prior_to.max(retire_prior_to);
        self.max_peer_retire_prior_to = retire_prior_to;
        self.retire_peer_cids_below(retire_prior_to);

        // RFC 9000 section 5.1.2 recommends supporting at least twice the
        // active-CID limit while bounding locally retired CIDs. A small fixed
        // slack lets a legal burst arrive before the next send-path drain.
        let pending_retirement_limit = self.pending_peer_cid_retirement_limit;
        let pending_retirements = self.pending_peer_cid_retirement_count();
        if sequence_number < retire_prior_to && self.peer_cid_retirement_was_sent(sequence_number) {
            // RFC 9000 section 19.15 requires NEW_CONNECTION_ID
            // retransmissions to remain idempotent. Full identity is retained
            // for sparse and recent-prefix entries so conflicting reuse can be
            // rejected. Older prefix identities are deliberately compacted:
            // the RFC only permits, rather than requires, treating conflicting
            // reuse as an error, while still requiring exact replays not to
            // enqueue a duplicate retirement.
            if let Some(existing) = self.sent_peer_cid_identity(sequence_number) {
                Self::validate_peer_cid_identity(
                    sequence_number,
                    existing,
                    &cid,
                    stateless_reset_token,
                )?;
            }
            self.rotate_away_from_retired_active_peer_cid();
            return Ok(());
        }
        if sequence_number < retire_prior_to {
            if let Some(existing) = self.queued_peer_retirement_identities.get(&sequence_number) {
                Self::validate_peer_cid_identity(
                    sequence_number,
                    existing,
                    &cid,
                    stateless_reset_token,
                )?;
                self.rotate_away_from_retired_active_peer_cid();
                return Ok(());
            }
        }
        if let Some(existing_index) = self
            .peer
            .iter()
            .position(|entry| entry.sequence_number == sequence_number)
        {
            let existing = RetiredPeerCidIdentity::from(&self.peer[existing_index]);
            Self::validate_peer_cid_identity(
                sequence_number,
                &existing,
                &cid,
                stateless_reset_token,
            )?;

            if sequence_number < retire_prior_to {
                self.peer[existing_index].retired = true;
            }
            self.rotate_away_from_retired_active_peer_cid();
            return Ok(());
        }

        let new_cid_is_retired = sequence_number < retire_prior_to;
        let retained_retirement_state = pending_retirements.saturating_add(
            u64::try_from(self.sparse_retired_peer_identities.len()).unwrap_or(u64::MAX),
        );
        if retained_retirement_state > pending_retirement_limit
            || (new_cid_is_retired && retained_retirement_state == pending_retirement_limit)
        {
            return Err(QuicError::Transport(
                TransportErrorCode::ConnectionIdLimitError,
                format!(
                    "peer exceeded pending retired connection ID limit {pending_retirement_limit}"
                ),
            ));
        }

        if sequence_number >= retire_prior_to
            && u64::try_from(self.active_peer_cid_count()).unwrap_or(u64::MAX)
                >= self.local_active_connection_id_limit
        {
            return Err(QuicError::Transport(
                TransportErrorCode::ConnectionIdLimitError,
                format!(
                    "peer exceeded active_connection_id_limit {}",
                    self.local_active_connection_id_limit
                ),
            ));
        }

        self.peer.push(IssuedConnectionId {
            sequence_number,
            cid,
            stateless_reset_token: Some(stateless_reset_token),
            retired: sequence_number < retire_prior_to,
            advertised_to_peer: true,
        });

        self.rotate_away_from_retired_active_peer_cid();
        Ok(())
    }

    /// Retire a local CID by sequence number (peer sent RETIRE_CONNECTION_ID).
    #[cfg(test)]
    pub fn retire_local_cid(&mut self, sequence_number: u64) -> Result<(), QuicError> {
        self.retire_local_cid_from_packet(sequence_number, None)
    }

    /// Retire a local CID while validating the DCID of the carrying packet.
    pub fn retire_local_cid_from_packet(
        &mut self,
        sequence_number: u64,
        packet_dcid: Option<&ConnectionId>,
    ) -> Result<(), QuicError> {
        let issued_but_unadvertised = self
            .issued
            .iter()
            .any(|entry| entry.sequence_number == sequence_number && !entry.advertised_to_peer);
        if sequence_number > self.largest_advertised_local_sequence || issued_but_unadvertised {
            return Err(QuicError::Transport(
                TransportErrorCode::ProtocolViolation,
                format!(
                    "RETIRE_CONNECTION_ID sequence {sequence_number} was not advertised; largest advertised sequence is {}",
                    self.largest_advertised_local_sequence
                ),
            ));
        }

        if packet_dcid.is_some_and(|packet_dcid| {
            self.issued
                .iter()
                .any(|entry| entry.sequence_number == sequence_number && entry.cid == *packet_dcid)
        }) {
            return Err(QuicError::Transport(
                TransportErrorCode::ProtocolViolation,
                format!(
                    "RETIRE_CONNECTION_ID sequence {sequence_number} refers to the carrying packet DCID"
                ),
            ));
        }

        for entry in &mut self.issued {
            if entry.sequence_number == sequence_number {
                entry.retired = true;
            }
        }
        self.prune_retired_local_cids();
        if self.issued.is_empty() {
            self.issue_new_cid()?;
        }
        Ok(())
    }

    /// Get the active peer CID to use as our DCID.
    pub fn active_peer_cid(&self) -> &ConnectionId {
        &self.peer[self.active_peer_cid_index].cid
    }

    /// Rotate to another non-retired peer CID, if one is available.
    pub fn rotate_active_peer_cid(&mut self) -> bool {
        if let Some((new_index, _)) = self
            .peer
            .iter()
            .enumerate()
            .filter(|(index, entry)| *index != self.active_peer_cid_index && !entry.retired)
            .max_by_key(|(_, entry)| entry.sequence_number)
        {
            self.active_peer_cid_index = new_index;
            true
        } else {
            false
        }
    }

    /// Get the primary (first non-retired) local CID.
    pub fn primary_local_cid(&self) -> &ConnectionId {
        self.issued
            .iter()
            .find(|e| !e.retired)
            .map(|e| &e.cid)
            .unwrap_or(&self.issued[0].cid)
    }

    /// Find a local CID by its bytes (for routing incoming packets).
    #[cfg(test)]
    pub fn find_local_cid(&self, cid_bytes: &[u8]) -> Option<&IssuedConnectionId> {
        self.issued
            .iter()
            .find(|e| !e.retired && e.cid.as_slice() == cid_bytes)
    }

    /// Get the CID length used by this connection.
    pub fn cid_len(&self) -> u8 {
        self.cid_len
    }

    /// Replace the active peer CID (used during Retry handling).
    ///
    /// The Retry SCID becomes the new peer CID. The old initial peer CID
    /// is discarded since Initial keys will be re-derived.
    pub fn set_peer_cid(&mut self, cid: ConnectionId) {
        self.peer[self.active_peer_cid_index].cid = cid;
    }

    /// Attach a stateless reset token to the primary local CID.
    pub fn set_primary_local_stateless_reset_token(&mut self, token: [u8; 16]) {
        self.issued[0].stateless_reset_token = Some(token);
    }

    /// Attach a stateless reset token to the active peer CID.
    pub fn set_active_peer_stateless_reset_token(&mut self, token: [u8; 16]) {
        self.peer[self.active_peer_cid_index].stateless_reset_token = Some(token);
    }

    /// Check if a 16-byte token matches any known peer stateless reset token.
    ///
    /// Used to detect stateless reset packets (RFC 9000 §10.3).
    pub fn is_peer_stateless_reset_token(&self, token: &[u8; 16]) -> bool {
        bool::from(
            self.peer
                .iter()
                .filter(|entry| !entry.retired)
                .filter_map(|entry| entry.stateless_reset_token.as_ref())
                .fold(Choice::from(0), |matched, known_token| {
                    matched | known_token.ct_eq(token)
                }),
        )
    }

    /// Count the non-retired local CIDs we currently advertise.
    pub fn active_local_cid_count(&self) -> usize {
        self.issued.iter().filter(|entry| !entry.retired).count()
    }

    /// Count peer-issued CIDs that have not been retired.
    pub fn active_peer_cid_count(&self) -> usize {
        self.peer.iter().filter(|entry| !entry.retired).count()
    }

    /// The smallest sequence number that is still active locally.
    pub fn local_retire_prior_to(&self) -> u64 {
        self.issued
            .iter()
            .filter(|entry| !entry.retired)
            .map(|entry| entry.sequence_number)
            .min()
            .unwrap_or(0)
    }

    /// Take local CIDs that still need a NEW_CONNECTION_ID frame.
    pub fn take_unadvertised_local_cids(&mut self) -> Vec<IssuedConnectionId> {
        let mut pending = Vec::new();
        for entry in &self.issued {
            if !entry.retired
                && !entry.advertised_to_peer
                && self
                    .queued_local_cid_sequences
                    .insert(entry.sequence_number)
            {
                pending.push(entry.clone());
            }
        }
        self.prune_retired_local_cids();
        pending
    }

    /// Record that a NEW_CONNECTION_ID frame reached the UDP send boundary.
    pub fn record_local_cid_advertised(&mut self, sequence_number: u64) {
        self.queued_local_cid_sequences.remove(&sequence_number);
        if let Some(entry) = self
            .issued
            .iter_mut()
            .find(|entry| entry.sequence_number == sequence_number)
        {
            entry.advertised_to_peer = true;
        }
        self.largest_advertised_local_sequence =
            self.largest_advertised_local_sequence.max(sequence_number);
    }

    /// Take peer CIDs that need RETIRE_CONNECTION_ID frames sent.
    pub fn take_peer_cids_to_retire(&mut self) -> Vec<u64> {
        let active_seq = self.peer[self.active_peer_cid_index].sequence_number;
        let mut retired_entries = Vec::new();
        let mut retained = Vec::with_capacity(self.peer.len());
        let mut new_active_index = 0usize;

        for entry in self.peer.drain(..) {
            if entry.retired && entry.sequence_number != active_seq {
                retired_entries.push(entry);
                continue;
            }

            if entry.sequence_number == active_seq {
                new_active_index = retained.len();
            }
            retained.push(entry);
        }

        self.peer = retained;
        self.active_peer_cid_index = new_active_index;
        let mut retire = Vec::with_capacity(retired_entries.len());
        for entry in retired_entries {
            retire.push(entry.sequence_number);
            self.queued_peer_retirement_identities
                .insert(entry.sequence_number, RetiredPeerCidIdentity::from(&entry));
        }
        retire
    }

    /// Iterate over non-retired local CIDs.
    pub fn local_cids(&self) -> impl Iterator<Item = &IssuedConnectionId> {
        self.issued.iter().filter(|entry| !entry.retired)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record_retirements_sent(manager: &mut ConnectionIdManager, sequences: &[u64]) {
        for sequence_number in sequences {
            manager.record_peer_cid_retirement_sent(*sequence_number);
        }
    }

    #[test]
    fn basic_lifecycle() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);

        let mgr = ConnectionIdManager::new(local.clone(), peer.clone());
        assert_eq!(mgr.active_peer_cid().as_slice(), peer.as_slice());
        assert_eq!(mgr.cid_len(), 4);
        assert!(mgr.find_local_cid(local.as_slice()).is_some());
    }

    #[test]
    fn issue_new_cid() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);

        let new_cid = mgr.issue_new_cid().unwrap();
        assert_eq!(new_cid.sequence_number, 1);
        assert_eq!(new_cid.cid.len(), 4);
        assert!(new_cid.stateless_reset_token.is_some());
        assert!(!new_cid.advertised_to_peer);
    }

    #[test]
    fn issue_new_cid_rejects_exhausted_sequence_space() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);
        mgr.next_sequence = packet::MAX_VARINT;

        let final_cid = mgr.issue_new_cid().unwrap();
        assert_eq!(final_cid.sequence_number, packet::MAX_VARINT);
        let issued_count = mgr.issued.len();

        let err = mgr.issue_new_cid().unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::InternalError, _)
        ));
        assert_eq!(mgr.issued.len(), issued_count);
    }

    #[test]
    fn retire_local_cid() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local.clone(), peer);

        mgr.retire_local_cid(0).unwrap();
        assert!(mgr.find_local_cid(local.as_slice()).is_none());
    }

    #[test]
    fn retire_local_cid_rejects_sequences_not_advertised_to_peer() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);

        let err = mgr.retire_local_cid(1).unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));

        let issued = mgr.issue_new_cid().unwrap();
        let err = mgr.retire_local_cid(issued.sequence_number).unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));

        mgr.take_unadvertised_local_cids();
        let err = mgr.retire_local_cid(issued.sequence_number).unwrap_err();
        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));

        mgr.record_local_cid_advertised(issued.sequence_number);
        mgr.retire_local_cid(issued.sequence_number).unwrap();
    }

    #[test]
    fn retire_local_cid_rejects_unadvertised_gap_below_largest_sequence() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);

        let gap = mgr.issue_new_cid().unwrap();
        let advertised = mgr.issue_new_cid().unwrap();
        mgr.record_local_cid_advertised(advertised.sequence_number);

        let error = mgr.retire_local_cid(gap.sequence_number).unwrap_err();
        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));
        assert!(mgr
            .issued
            .iter()
            .any(|entry| entry.sequence_number == gap.sequence_number && !entry.retired));
    }

    #[test]
    fn retire_local_cid_rejects_carrying_packet_dcid() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local.clone(), peer);

        let error = mgr
            .retire_local_cid_from_packet(0, Some(&local))
            .unwrap_err();

        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));
        assert_eq!(mgr.issued.len(), 1);
        assert!(!mgr.issued[0].retired);
    }

    #[test]
    fn add_and_retire_peer_cids() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);

        let new_peer_cid = ConnectionId::from_slice(&[9, 10, 11, 12]);
        mgr.add_peer_cid(1, new_peer_cid, [0xbb; 16], 1).unwrap();

        // Original CID (seq 0) should be retired
        let to_retire = mgr.take_peer_cids_to_retire();
        assert_eq!(to_retire, vec![0]);
        assert_eq!(mgr.active_peer_cid().as_slice(), &[9, 10, 11, 12]);
    }

    #[test]
    fn duplicate_peer_sequence_numbers_are_ignored() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);

        mgr.add_peer_cid(1, ConnectionId::from_slice(&[9, 10, 11, 12]), [0xbb; 16], 0)
            .unwrap();
        mgr.add_peer_cid(1, ConnectionId::from_slice(&[9, 10, 11, 12]), [0xbb; 16], 1)
            .unwrap();

        assert_eq!(mgr.peer.len(), 2);
        assert_eq!(mgr.peer[1].cid.as_slice(), &[9, 10, 11, 12]);
        assert_eq!(mgr.active_peer_cid().as_slice(), &[9, 10, 11, 12]);
    }

    #[test]
    fn conflicting_duplicate_peer_sequence_numbers_error() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);

        mgr.add_peer_cid(1, ConnectionId::from_slice(&[9, 10, 11, 12]), [0xbb; 16], 0)
            .unwrap();
        let err = mgr
            .add_peer_cid(
                1,
                ConnectionId::from_slice(&[13, 14, 15, 16]),
                [0xcc; 16],
                0,
            )
            .unwrap_err();

        assert!(matches!(
            err,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));
    }

    #[test]
    fn set_primary_local_stateless_reset_token() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);

        let token = [0xcc; 16];
        mgr.set_primary_local_stateless_reset_token(token);

        assert_eq!(mgr.issued[0].stateless_reset_token, Some(token));
    }

    #[test]
    fn peer_stateless_reset_token_matches_known_token_only() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);
        let token = [0xcc; 16];
        mgr.set_active_peer_stateless_reset_token(token);

        assert!(mgr.is_peer_stateless_reset_token(&token));
        assert!(!mgr.is_peer_stateless_reset_token(&[0xcd; 16]));
    }

    #[test]
    fn retired_peer_stateless_reset_token_no_longer_matches() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);
        let retired_token = [0xcc; 16];
        let active_token = [0xdd; 16];
        mgr.set_active_peer_stateless_reset_token(retired_token);

        mgr.add_peer_cid(
            1,
            ConnectionId::from_slice(&[9, 10, 11, 12]),
            active_token,
            1,
        )
        .unwrap();

        assert!(!mgr.is_peer_stateless_reset_token(&retired_token));
        assert!(mgr.is_peer_stateless_reset_token(&active_token));
    }

    #[test]
    fn take_unadvertised_local_cids_marks_entries_queued() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);

        let issued = mgr.issue_new_cid().unwrap();
        let pending = mgr.take_unadvertised_local_cids();

        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].sequence_number, issued.sequence_number);
        assert!(mgr.take_unadvertised_local_cids().is_empty());
        assert!(!mgr.issued[1].advertised_to_peer);
    }

    #[test]
    fn retire_local_cid_prunes_retired_entries() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);

        let seq1 = mgr.issue_new_cid().unwrap().sequence_number;
        let seq2 = mgr.issue_new_cid().unwrap().sequence_number;
        for entry in mgr.take_unadvertised_local_cids() {
            mgr.record_local_cid_advertised(entry.sequence_number);
        }

        mgr.retire_local_cid(0).unwrap();
        mgr.retire_local_cid(seq1).unwrap();

        assert_eq!(mgr.issued.len(), 1);
        assert_eq!(mgr.issued[0].sequence_number, seq2);
        assert!(!mgr.issued[0].retired);
    }

    #[test]
    fn rotate_active_peer_cid_switches_to_another_advertised_peer_id() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);
        let original = mgr.active_peer_cid().clone();

        let replacement = ConnectionId::from_slice(&[9, 10, 11, 12]);
        mgr.add_peer_cid(1, replacement.clone(), [0xdd; 16], 0)
            .unwrap();

        assert!(mgr.rotate_active_peer_cid());
        assert_eq!(mgr.active_peer_cid().as_slice(), replacement.as_slice());
        assert!(mgr.rotate_active_peer_cid());
        assert_eq!(mgr.active_peer_cid().as_slice(), original.as_slice());
    }

    #[test]
    fn rotate_active_peer_cid_falls_back_to_older_advertised_id() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new_with_active_connection_id_limit(local, peer, 3);

        let older = ConnectionId::from_slice(&[9, 10, 11, 12]);
        let newest = ConnectionId::from_slice(&[13, 14, 15, 16]);
        mgr.add_peer_cid(1, older.clone(), [0xdd; 16], 0).unwrap();
        mgr.add_peer_cid(2, newest.clone(), [0xee; 16], 0).unwrap();

        assert!(mgr.rotate_active_peer_cid());
        assert_eq!(mgr.active_peer_cid().as_slice(), newest.as_slice());
        assert!(mgr.rotate_active_peer_cid());
        assert_eq!(mgr.active_peer_cid().as_slice(), older.as_slice());
    }

    #[test]
    fn retire_only_local_cid_immediately_issues_replacement() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local.clone(), peer);

        mgr.retire_local_cid(0).unwrap();

        assert_eq!(mgr.active_local_cid_count(), 1);
        assert_ne!(mgr.primary_local_cid().as_slice(), local.as_slice());
        assert_eq!(mgr.issued.len(), 1);
        assert_eq!(mgr.issued[0].sequence_number, 1);
        assert!(!mgr.issued[0].retired);
        assert!(!mgr.issued[0].advertised_to_peer);
    }

    #[test]
    fn add_peer_cid_tracks_highest_retire_prior_to_across_reordering() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);

        mgr.add_peer_cid(5, ConnectionId::from_slice(&[9, 10, 11, 12]), [0xaa; 16], 5)
            .unwrap();
        mgr.add_peer_cid(
            3,
            ConnectionId::from_slice(&[13, 14, 15, 16]),
            [0xbb; 16],
            3,
        )
        .unwrap();

        let to_retire = mgr.take_peer_cids_to_retire();
        assert_eq!(to_retire, vec![0, 3]);
        assert_eq!(mgr.active_peer_cid().as_slice(), &[9, 10, 11, 12]);
    }

    #[test]
    fn add_peer_cid_bounds_retired_on_arrival_entries() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);
        let limit = ConnectionIdManager::pending_peer_cid_retirement_limit(2);
        let active_sequence = limit + 1;

        mgr.add_peer_cid(
            active_sequence,
            ConnectionId::from_slice(&[0xaa; 4]),
            [0xaa; 16],
            active_sequence,
        )
        .unwrap();
        for sequence_number in 1..limit {
            mgr.add_peer_cid(
                sequence_number,
                ConnectionId::from_slice(&[sequence_number as u8; 4]),
                [sequence_number as u8; 16],
                0,
            )
            .unwrap();
        }

        let error = mgr
            .add_peer_cid(
                limit,
                ConnectionId::from_slice(&[limit as u8; 4]),
                [limit as u8; 16],
                0,
            )
            .unwrap_err();

        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::ConnectionIdLimitError, _)
        ));
        let first_retirements = mgr.take_peer_cids_to_retire();
        assert_eq!(first_retirements, (0..limit).collect::<Vec<_>>());
        record_retirements_sent(&mut mgr, &first_retirements);
        assert_eq!(mgr.active_peer_cid().as_slice(), &[0xaa; 4]);
    }

    #[test]
    fn replay_after_retirement_drain_is_idempotent_at_pending_limit() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);
        let limit = ConnectionIdManager::pending_peer_cid_retirement_limit(2);
        let active_sequence = limit.saturating_mul(2).saturating_add(1);

        mgr.add_peer_cid(
            active_sequence,
            ConnectionId::from_slice(&[0xaa; 4]),
            [0xaa; 16],
            active_sequence,
        )
        .unwrap();
        for sequence_number in 1..limit {
            mgr.add_peer_cid(
                sequence_number,
                ConnectionId::from_slice(&[sequence_number as u8; 4]),
                [sequence_number as u8; 16],
                0,
            )
            .unwrap();
        }
        let first_retirements = mgr.take_peer_cids_to_retire();
        assert_eq!(first_retirements, (0..limit).collect::<Vec<_>>());
        record_retirements_sent(&mut mgr, &first_retirements);

        for sequence_number in limit..limit.saturating_mul(2) {
            mgr.add_peer_cid(
                sequence_number,
                ConnectionId::from_slice(&[sequence_number as u8; 4]),
                [sequence_number as u8; 16],
                0,
            )
            .unwrap();
        }

        mgr.add_peer_cid(1, ConnectionId::from_slice(&[1; 4]), [1; 16], 0)
            .unwrap();
        assert_eq!(
            mgr.take_peer_cids_to_retire(),
            (limit..limit.saturating_mul(2)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn replay_after_retirement_drain_rejects_conflicting_identity() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);

        mgr.add_peer_cid(10, ConnectionId::from_slice(&[10; 4]), [10; 16], 10)
            .unwrap();
        for sequence_number in 1..=2 {
            mgr.add_peer_cid(
                sequence_number,
                ConnectionId::from_slice(&[sequence_number as u8; 4]),
                [sequence_number as u8; 16],
                0,
            )
            .unwrap();
        }
        let retirements = mgr.take_peer_cids_to_retire();
        assert_eq!(retirements, vec![0, 1, 2]);
        record_retirements_sent(&mut mgr, &retirements);

        let changed_cid = mgr
            .add_peer_cid(1, ConnectionId::from_slice(&[9; 4]), [1; 16], 0)
            .unwrap_err();
        assert!(matches!(
            changed_cid,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));

        let changed_token = mgr
            .add_peer_cid(2, ConnectionId::from_slice(&[2; 4]), [9; 16], 0)
            .unwrap_err();
        assert!(matches!(
            changed_token,
            QuicError::Transport(TransportErrorCode::ProtocolViolation, _)
        ));
    }

    #[test]
    fn sparse_retirement_history_is_bounded() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);
        let limit = ConnectionIdManager::pending_peer_cid_retirement_limit(2);
        let active_sequence = limit.saturating_mul(4).saturating_add(1);

        mgr.add_peer_cid(
            active_sequence,
            ConnectionId::from_slice(&[0xaa; 4]),
            [0xaa; 16],
            active_sequence,
        )
        .unwrap();
        let initial_retirement = mgr.take_peer_cids_to_retire();
        assert_eq!(initial_retirement, vec![0]);
        record_retirements_sent(&mut mgr, &initial_retirement);

        for sequence_number in (2..=limit.saturating_mul(2)).step_by(2) {
            mgr.add_peer_cid(
                sequence_number,
                ConnectionId::from_slice(&[sequence_number as u8; 4]),
                [sequence_number as u8; 16],
                0,
            )
            .unwrap();
            let retirement = mgr.take_peer_cids_to_retire();
            assert_eq!(retirement, vec![sequence_number]);
            record_retirements_sent(&mut mgr, &retirement);
        }

        assert_eq!(mgr.sparse_retired_peer_identities.len(), limit as usize);
        let rejected_sequence = limit.saturating_mul(2).saturating_add(2);
        let error = mgr
            .add_peer_cid(
                rejected_sequence,
                ConnectionId::from_slice(&[rejected_sequence as u8; 4]),
                [rejected_sequence as u8; 16],
                0,
            )
            .unwrap_err();
        assert!(matches!(
            error,
            QuicError::Transport(TransportErrorCode::ConnectionIdLimitError, _)
        ));
    }

    #[test]
    fn recent_retirement_identity_history_is_bounded() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut manager = ConnectionIdManager::new(local, peer);
        let history_limit = manager.retired_peer_identity_limit;
        let final_sequence = history_limit as u64 + 5;

        for sequence_number in 1..=final_sequence {
            let marker = u8::try_from(sequence_number).unwrap();
            manager
                .add_peer_cid(
                    sequence_number,
                    ConnectionId::from_slice(&[marker, marker, marker, marker]),
                    [marker; 16],
                    sequence_number,
                )
                .unwrap();
            let retirements = manager.take_peer_cids_to_retire();
            assert_eq!(retirements, vec![sequence_number - 1]);
            record_retirements_sent(&mut manager, &retirements);
        }

        assert_eq!(manager.recent_retired_peer_identities.len(), history_limit);
        assert_eq!(
            manager
                .recent_retired_peer_identities
                .first_key_value()
                .map(|(sequence, _)| *sequence),
            Some(final_sequence - history_limit as u64)
        );
        assert_eq!(
            manager
                .recent_retired_peer_identities
                .last_key_value()
                .map(|(sequence, _)| *sequence),
            Some(final_sequence - 1)
        );
    }

    #[test]
    fn local_retire_prior_to_advances_after_local_cid_retirement() {
        let local = ConnectionId::from_slice(&[1, 2, 3, 4]);
        let peer = ConnectionId::from_slice(&[5, 6, 7, 8]);
        let mut mgr = ConnectionIdManager::new(local, peer);

        mgr.issue_new_cid().unwrap();
        mgr.retire_local_cid(0).unwrap();

        assert_eq!(mgr.local_retire_prior_to(), 1);
    }
}

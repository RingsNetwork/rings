//! Successor list view of the local node.
//!
//! When projected from a [`PeerRing`](crate::dht::PeerRing), [`SuccessorSeq`] reads (and in test
//! fixtures, mutates) [`TopologyState::successors`](crate::dht::topology::TopologyState) directly
//! under the ring's single `RingTopology` mutex (#1377),
//! eliminating a separate `RwLock<Vec<Did>>` mirror and snapshot/commit copies.
#![deny(missing_docs)]
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;

use crate::dht::chord::RingTopology;
#[cfg(test)]
use crate::dht::topology;
use crate::dht::Did;
use crate::error::Error;
use crate::error::Result;

/// Backing store of a [`SuccessorSeq`].
#[derive(Clone, Debug)]
enum SuccessorBackend {
    /// Direct projection over a [`PeerRing`]'s canonical [`RingTopology`] state.
    Ring(Arc<Mutex<RingTopology>>),
    /// Standalone list used when constructing a [`SuccessorSeq`] outside a [`PeerRing`].
    Standalone(Arc<RwLock<Vec<Did>>>),
}

/// Committed successor list with a fixed capacity `r`.
///
/// Invariant: the held vector is sorted by clockwise distance from the local node, contains
/// neither duplicates nor the local node, and holds at most `capacity()` entries.
#[derive(Debug, Clone)]
pub struct SuccessorSeq {
    /// Local identity defining clockwise order and the empty-list fallback.
    did: Did,
    /// Fixed upper bound on the number of committed successors.
    max: u8,
    /// Shared backing topology or standalone list.
    backend: SuccessorBackend,
}

impl SuccessorSeq {
    /// An empty standalone list for `did` with capacity `max`.
    pub fn new(did: Did, max: u8) -> Self {
        Self {
            did,
            max,
            backend: SuccessorBackend::Standalone(Arc::new(RwLock::new(Vec::new()))),
        }
    }

    /// Project a [`SuccessorSeq`] view directly over a [`PeerRing`]'s [`RingTopology`].
    pub(crate) fn from_ring(did: Did, max: u8, topology: Arc<Mutex<RingTopology>>) -> Self {
        Self {
            did,
            max,
            backend: SuccessorBackend::Ring(topology),
        }
    }

    /// Run a read-only observation on the committed successor slice.
    fn with_successors<T>(&self, observe: impl FnOnce(&[Did]) -> Result<T>) -> Result<T> {
        match &self.backend {
            SuccessorBackend::Ring(topology) => {
                let guard = topology.lock().map_err(|_| Error::FailedToReadSuccessors)?;
                observe(&guard.state.successors)
            }
            SuccessorBackend::Standalone(list) => {
                let guard = list.read().map_err(|_| Error::FailedToReadSuccessors)?;
                observe(&guard)
            }
        }
    }

    /// The capacity `r` of the list.
    pub fn capacity(&self) -> usize {
        self.max.into()
    }

    /// Whether `did` is a committed successor.
    pub fn contains(&self, did: &Did) -> Result<bool> {
        self.with_successors(|succs| Ok(succs.contains(did)))
    }

    /// Whether the node currently knows no successor.
    pub fn is_empty(&self) -> Result<bool> {
        self.with_successors(|succs| Ok(succs.is_empty()))
    }

    /// The successor at `index` in clockwise order.
    pub fn get(&self, index: usize) -> Result<Did> {
        self.with_successors(|succs| {
            succs
                .get(index)
                .copied()
                .ok_or(Error::SuccessorIndexOutOfBounds {
                    index,
                    len: succs.len(),
                })
        })
    }

    /// The successor head, or the local node when the list is empty.
    pub fn min(&self) -> Result<Did> {
        self.with_successors(|succs| Ok(succs.first().copied().unwrap_or(self.did)))
    }

    /// A copy of the committed list.
    pub fn list(&self) -> Result<Vec<Did>> {
        self.with_successors(|succs| Ok(succs.to_vec()))
    }
}

/// Direct test setup that bypasses the topology transition while preserving [`topology::successors`].
#[cfg(test)]
impl SuccessorSeq {
    /// Commit `successors` verbatim into the backing store (test helper).
    pub(crate) fn replace_state(&self, successors: &[Did]) -> Result<()> {
        match &self.backend {
            SuccessorBackend::Ring(topology) => {
                let mut guard = topology
                    .lock()
                    .map_err(|_| Error::FailedToWriteSuccessors)?;
                guard.state.successors = successors.to_vec();
                Ok(())
            }
            SuccessorBackend::Standalone(list) => {
                *list.write().map_err(|_| Error::FailedToWriteSuccessors)? = successors.to_vec();
                Ok(())
            }
        }
    }

    /// Insert `successor`; `Some` when it was retained under the capacity.
    pub(crate) fn update(&self, successor: Did) -> Result<Option<Did>> {
        let retained = self.extend(&[successor])?;
        Ok(retained.into_iter().next())
    }

    /// Insert every candidate; returns the newly retained ones in list order.
    pub(crate) fn extend(&self, candidates: &[Did]) -> Result<Vec<Did>> {
        let before = self.list()?;
        let mut known = before.clone();
        known.extend_from_slice(candidates);
        let next = topology::successors(&known, self.did, self.capacity());
        self.replace_state(&next)?;
        Ok(next
            .into_iter()
            .filter(|did| !before.contains(did))
            .collect())
    }

    /// Drop `did` from the list.
    pub(crate) fn remove(&self, did: Did) -> Result<()> {
        let next = self
            .list()?
            .into_iter()
            .filter(|current| *current != did)
            .collect::<Vec<_>>();
        self.replace_state(&next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dht::tests::gen_ordered_dids;

    #[test]
    fn test_replace_state_commits_the_transition_value_verbatim() -> Result<()> {
        let dids = gen_ordered_dids(4);
        let succ = SuccessorSeq::new(dids[0], 3);
        assert!(succ.is_empty()?);
        assert_eq!(succ.min()?, dids[0]);

        succ.replace_state(&dids[1..4])?;

        assert_eq!(succ.list()?, dids[1..4]);
        assert_eq!(succ.min()?, dids[1]);
        assert_eq!(succ.get(2)?, dids[3]);
        assert!(succ.contains(&dids[2])?);
        assert_eq!(succ.capacity(), 3);
        Ok(())
    }

    #[test]
    fn test_writer_follows_the_transition_law() -> Result<()> {
        let dids = gen_ordered_dids(7);
        let succ = SuccessorSeq::new(dids[4], 3);

        succ.extend(&[dids[2], dids[6], dids[0], dids[5], dids[3], dids[1]])?;
        assert_eq!(succ.list()?, vec![dids[5], dids[6], dids[0]]);

        assert_eq!(succ.update(dids[1])?, None);
        succ.remove(dids[6])?;
        assert_eq!(succ.list()?, vec![dids[5], dids[0]]);
        assert_eq!(succ.update(dids[6])?, Some(dids[6]));
        assert_eq!(succ.list()?, vec![dids[5], dids[6], dids[0]]);
        Ok(())
    }

    #[test]
    fn test_get_out_of_bounds_returns_typed_error() {
        let dids = gen_ordered_dids(1);
        let succ = SuccessorSeq::new(dids[0], 3);

        assert!(matches!(
            succ.get(0),
            Err(Error::SuccessorIndexOutOfBounds { index: 0, len: 0 })
        ));
    }
}

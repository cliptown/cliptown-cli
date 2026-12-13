//! Pure, bounded retention planning; no filesystem, database, network or key I/O.
//! The adapter must authenticate receipts and supply a consistent metadata snapshot.
//! This module is not authorization to delete and never executes a plan.
use std::collections::HashSet;

pub const MAX_PLAN_ROWS: usize = 100_000;
pub const MAX_BATCH: usize = 256;
pub const LARGE_CLIP_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RevisionIdentity {
    pub clip_id: [u8; 16],
    pub revision: u64,
    pub digest: [u8; 32],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClipMetadata {
    pub identity: RevisionIdentity,
    pub logical_bytes: u64,
    pub last_used: i64,
    pub pinned: bool,
    pub pending: bool,
    pub d1_required: bool,
    /// Already authenticated receipt identities from the trusted adapter.
    pub neon_receipt: Option<RevisionIdentity>,
    pub d1_receipt: Option<RevisionIdentity>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetentionLimits {
    pub max_entries: usize,
    pub max_logical_bytes: u64,
    pub max_batch: usize,
}

#[derive(Debug, Eq, PartialEq)]
pub struct RetentionPlan {
    pub evict: Vec<RevisionIdentity>,
    pub remaining_entries: usize,
    pub remaining_logical_bytes: u64,
    pub target_met: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub enum PlanError {
    InvalidLimits,
    TooManyRows,
    DuplicateClip,
    InvalidRevision,
    ByteOverflow,
}

fn eligible(clip: &ClipMetadata) -> bool {
    !clip.pinned
        && !clip.pending
        && clip.neon_receipt == Some(clip.identity)
        && (!clip.d1_required || clip.d1_receipt == Some(clip.identity))
}

/// Snapshot-local logical byte accounting only; not physical SQLite reclaimable bytes.
/// Never trusts D1 as a substitute for Neon. A later apply must recheck all guards,
/// the snapshot identity, authenticated receipts and exclusive lock transactionally.
pub fn plan_retention(
    clips: &[ClipMetadata],
    limits: RetentionLimits,
) -> Result<RetentionPlan, PlanError> {
    if limits.max_entries == 0
        || limits.max_logical_bytes == 0
        || !(1..=MAX_BATCH).contains(&limits.max_batch)
    {
        return Err(PlanError::InvalidLimits);
    }
    if clips.len() > MAX_PLAN_ROWS {
        return Err(PlanError::TooManyRows);
    }
    let mut seen = HashSet::with_capacity(clips.len());
    let mut bytes = 0_u64;
    for clip in clips {
        if clip.identity.revision == 0 {
            return Err(PlanError::InvalidRevision);
        }
        if !seen.insert(clip.identity.clip_id) {
            return Err(PlanError::DuplicateClip);
        }
        bytes = bytes
            .checked_add(clip.logical_bytes)
            .ok_or(PlanError::ByteOverflow)?;
    }
    let mut count = clips.len();
    let mut evict = Vec::with_capacity(limits.max_batch.min(count));
    if count > limits.max_entries || bytes > limits.max_logical_bytes {
        let mut candidates: Vec<_> = clips.iter().filter(|clip| eligible(clip)).collect();
        candidates.sort_unstable_by_key(|clip| {
            (
                clip.logical_bytes <= LARGE_CLIP_BYTES,
                clip.last_used,
                clip.identity.clip_id,
            )
        });
        for clip in candidates.into_iter().take(limits.max_batch) {
            if count <= limits.max_entries && bytes <= limits.max_logical_bytes {
                break;
            }
            evict.push(clip.identity);
            count -= 1;
            bytes -= clip.logical_bytes;
        }
    }
    Ok(RetentionPlan {
        evict,
        remaining_entries: count,
        remaining_logical_bytes: bytes,
        target_met: count <= limits.max_entries && bytes <= limits.max_logical_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: u8, bytes: u64, last_used: i64) -> ClipMetadata {
        let identity = RevisionIdentity {
            clip_id: [id; 16],
            revision: 1,
            digest: [id; 32],
        };
        ClipMetadata {
            identity,
            logical_bytes: bytes,
            last_used,
            pinned: false,
            pending: false,
            d1_required: true,
            neon_receipt: Some(identity),
            d1_receipt: Some(identity),
        }
    }

    fn limits(max_entries: usize, max_logical_bytes: u64) -> RetentionLimits {
        RetentionLimits {
            max_entries,
            max_logical_bytes,
            max_batch: MAX_BATCH,
        }
    }

    #[test]
    fn all_guard_combinations_fail_closed() {
        let base = row(1, 10, 0);
        let mut checked = 0;
        for pinned in [false, true] {
            for pending in [false, true] {
                for d1_required in [false, true] {
                    for neon in 0..4 {
                        for d1 in 0..4 {
                            let receipts = [
                                None,
                                Some(base.identity),
                                Some(RevisionIdentity {
                                    revision: 2,
                                    ..base.identity
                                }),
                                Some(RevisionIdentity {
                                    digest: [99; 32],
                                    ..base.identity
                                }),
                            ];
                            let clip = ClipMetadata {
                                pinned,
                                pending,
                                d1_required,
                                neon_receipt: receipts[neon],
                                d1_receipt: receipts[d1],
                                ..base
                            };
                            let plan = plan_retention(&[clip], limits(1, 1)).unwrap();
                            let expected =
                                !pinned && !pending && neon == 1 && (!d1_required || d1 == 1);
                            assert_eq!(plan.evict == vec![base.identity], expected);
                            assert_eq!(plan.target_met, expected);
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 128);
    }

    #[test]
    fn deterministic_priority_and_batch_limit() {
        let oldest_small = row(1, 10, 0);
        let newer_large = row(2, LARGE_CLIP_BYTES + 1, 4);
        let older_large = row(3, LARGE_CLIP_BYTES + 2, 3);
        let mut pinned = row(4, LARGE_CLIP_BYTES * 2, -1);
        pinned.pinned = true;
        let rows = [oldest_small, newer_large, older_large, pinned];
        let caps = RetentionLimits {
            max_batch: 1,
            ..limits(1, 1)
        };
        let plan = plan_retention(&rows, caps).unwrap();
        assert_eq!(plan.evict, vec![older_large.identity]);
        assert!(!plan.target_met);
        assert_eq!(plan.remaining_entries, 3);
        assert_eq!(plan.remaining_logical_bytes, 3 * LARGE_CLIP_BYTES + 11);
        let reversed: Vec<_> = rows.into_iter().rev().collect();
        assert_eq!(plan_retention(&reversed, caps).unwrap(), plan);
    }

    #[test]
    fn rejects_duplicates_and_overflow_and_does_not_evict_below_budget() {
        let clip = row(1, 10, 0);
        assert_eq!(
            plan_retention(&[clip, clip], limits(1, 1)),
            Err(PlanError::DuplicateClip)
        );
        assert_eq!(
            plan_retention(&[row(1, u64::MAX, 0), row(2, 1, 1)], limits(1, 1)),
            Err(PlanError::ByteOverflow)
        );
        let plan = plan_retention(&[clip], limits(1, 10)).unwrap();
        assert!(plan.evict.is_empty());
        assert!(plan.target_met);
    }
}

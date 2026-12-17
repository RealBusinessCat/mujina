// SPDX-License-Identifier: GPL-3.0-or-later

//! Turning Mujina [`HashTask`]s into S9 work, and nonces back into shares.
//!
//! - [`WorkGenerator`] walks a task's search space: for each extranonce
//!   (one merkle root) it hands out works of N midstates, each midstate a
//!   different BIP320 version from the job's version-rolling mask. When
//!   the versions run out it moves to the next extranonce; when those run
//!   out (or the job has a fixed merkle root) it rolls ntime.
//! - [`WorkRegistry`] remembers what was sent under each work ID, because
//!   the chips only report the work ID, the midstate index and the nonce.
//! - [`check_nonce`] rebuilds the full 80-byte header for a reported nonce
//!   and hashes it in software. Only nonces whose double SHA-256 really
//!   has 32 leading zero bits count as valid: anything else is a hardware
//!   error, so no share leaves this module unverified.

use std::sync::Arc;

use anyhow::{Result, bail};
use bitcoin::TxMerkleNode;
use bitcoin::block::{Header as BlockHeader, Version};
use bitcoin::consensus::serialize;
use bitcoin::hashes::Hash;
use bitcoin::pow::{Target, Work};

use crate::asic::bm1387::work::{Midstate, MidstateCount, WorkFrame, WorkSolution, midstate};
use crate::asic::hash_thread::{HashTask, Share};
use crate::job_source::{Extranonce, ExtranonceIter, GeneralPurposeBits, MerkleRootKind};

/// Place `counter`'s low bits into the set bits of `mask` (bit deposit):
/// the `counter`-th value a rolling mask allows.
fn deposit(mut counter: u32, mask: u16) -> u16 {
    let mut out = 0u16;
    let mut m = mask;
    while m != 0 && counter != 0 {
        let lowest = m & m.wrapping_neg();
        if counter & 1 != 0 {
            out |= lowest;
        }
        counter >>= 1;
        m &= m - 1;
    }
    out
}

/// What the registry keeps for one work ID.
#[derive(Debug, Clone)]
pub struct InFlight {
    pub task: Arc<HashTask>,
    pub merkle_root: TxMerkleNode,
    pub ntime: u32,
    pub extranonce: Option<Extranonce>,
    /// Version of each midstate, by midstate index.
    pub versions: Vec<Version>,
    /// Nonces already reported for this work (`(nonce, midstate)`).
    seen: Vec<(u32, u32)>,
}

impl InFlight {
    pub fn new(
        task: Arc<HashTask>,
        merkle_root: TxMerkleNode,
        ntime: u32,
        extranonce: Option<Extranonce>,
        versions: Vec<Version>,
    ) -> Self {
        Self {
            task,
            merkle_root,
            ntime,
            extranonce,
            versions,
            seen: Vec::new(),
        }
    }

    fn header(&self, midstate_idx: usize, nonce: u32) -> Option<BlockHeader> {
        Some(BlockHeader {
            version: *self.versions.get(midstate_idx)?,
            prev_blockhash: self.task.template.prev_blockhash,
            merkle_root: self.merkle_root,
            time: self.ntime,
            bits: self.task.template.bits,
            nonce,
        })
    }
}

/// Generates works for one task.
pub struct WorkGenerator {
    task: Arc<HashTask>,
    midstates: MidstateCount,
    version_mask: u16,
    /// Works available per merkle root and ntime.
    works_per_root: u32,
    /// Index of the next work under the current root.
    work_index: u32,
    extranonces: Option<ExtranonceIter>,
    first_extranonce: Option<Extranonce>,
    extranonce: Option<Extranonce>,
    merkle_root: TxMerkleNode,
    ntime: u32,
}

impl WorkGenerator {
    /// Prepare to hash `task` with `midstates` midstates per work.
    ///
    /// Multi-midstate work needs distinct versions, so the job must allow
    /// rolling at least log2(midstates) version bits.
    pub fn new(task: Arc<HashTask>, midstates: MidstateCount) -> Result<Self> {
        let version_mask = task.template.version.gp_bits_mask().to_u16();
        let rollable = version_mask.count_ones();
        if rollable < u32::from(midstates.log2()) {
            bail!(
                "job {} allows {rollable} version-rolling bits, but {} midstates per work need {}; \
                 set MUJINA_S9_MIDSTATES=1 for pools without version rolling",
                task.template.id,
                midstates.count(),
                midstates.log2()
            );
        }
        let works_per_root =
            ((1u64 << rollable) / midstates.count() as u64).min(u64::from(u32::MAX)) as u32;
        let (extranonces, first) = match (&task.template.merkle_root, task.extranonce_range) {
            (MerkleRootKind::Computed(_), Some(range)) => {
                let first = task.extranonce.unwrap_or_else(|| range.start());
                (Some(range.iter()), Some(first))
            }
            (MerkleRootKind::Computed(_), None) => match task.extranonce {
                Some(e) => (None, Some(e)),
                None => bail!("job {} needs an extranonce", task.template.id),
            },
            (MerkleRootKind::Fixed(_), _) => (None, None),
        };
        let merkle_root = Self::merkle_root_for(&task, first.as_ref())?;
        let ntime = task.ntime;
        Ok(Self {
            task,
            midstates,
            version_mask,
            works_per_root,
            work_index: 0,
            extranonces,
            first_extranonce: first,
            extranonce: first,
            merkle_root,
            ntime,
        })
    }

    fn merkle_root_for(task: &HashTask, extranonce: Option<&Extranonce>) -> Result<TxMerkleNode> {
        match (&task.template.merkle_root, extranonce) {
            (MerkleRootKind::Fixed(root), _) => Ok(*root),
            (MerkleRootKind::Computed(_), Some(e)) => task.template.compute_merkle_root(e),
            (MerkleRootKind::Computed(_), None) => bail!("job needs an extranonce"),
        }
    }

    pub fn task(&self) -> &Arc<HashTask> {
        &self.task
    }

    /// Move to fresh search space once every version under the current
    /// merkle root and ntime has been sent.
    fn advance_root(&mut self) -> Result<()> {
        self.work_index = 0;
        if let Some(iter) = self.extranonces.as_mut() {
            // The iterator starts at the range start, which is normally
            // the first extranonce; skip it so it is not hashed twice.
            let next = iter.by_ref().find(|e| Some(*e) != self.first_extranonce);
            if let Some(e) = next {
                self.extranonce = Some(e);
                self.merkle_root = self.task.template.compute_merkle_root(&e)?;
                return Ok(());
            }
            // Range exhausted: start over at the next ntime.
            self.extranonces = self.task.extranonce_range.map(|r| r.iter());
            self.extranonce = self.first_extranonce;
            self.merkle_root = Self::merkle_root_for(&self.task, self.first_extranonce.as_ref())?;
        }
        self.ntime = self.ntime.wrapping_add(1);
        Ok(())
    }

    /// Build the next work under `work_id`.
    pub fn next_work(&mut self, work_id: u32) -> Result<(WorkFrame, InFlight)> {
        if self.work_index >= self.works_per_root {
            self.advance_root()?;
        }
        let n = self.midstates.count() as u32;
        let base = self.task.template.version.base();
        let versions: Vec<Version> = (0..n)
            .map(|i| {
                let bits = deposit(self.work_index * n + i, self.version_mask);
                GeneralPurposeBits::new(bits).apply_to_version(base)
            })
            .collect();
        self.work_index += 1;

        let mut header = BlockHeader {
            version: versions[0],
            prev_blockhash: self.task.template.prev_blockhash,
            merkle_root: self.merkle_root,
            time: self.ntime,
            bits: self.task.template.bits,
            nonce: 0,
        };
        let mut midstates: Vec<Midstate> = Vec::with_capacity(versions.len());
        for v in &versions {
            header.version = *v;
            let bytes = serialize(&header);
            midstates.push(midstate(bytes[..64].try_into().expect("80-byte header")));
        }
        let bytes = serialize(&header);
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
        let frame = WorkFrame {
            work_id,
            merkle_tail: word(64),
            ntime: word(68),
            nbits: word(72),
            midstates,
        };
        let item = InFlight::new(
            Arc::clone(&self.task),
            self.merkle_root,
            self.ntime,
            self.extranonce,
            versions,
        );
        Ok((frame, item))
    }
}

/// Work IDs in flight, indexed by ID.
pub struct WorkRegistry {
    slots: Vec<Option<InFlight>>,
    next_id: u32,
}

impl WorkRegistry {
    /// Registry for `midstates` (which bounds the ID space), handing out
    /// IDs from `first_id` on (IDs below were used for opencore work).
    pub fn new(midstates: MidstateCount, first_id: u32) -> Self {
        let count = midstates.work_id_count();
        Self {
            slots: vec![None; count],
            next_id: first_id % count as u32,
        }
    }

    /// ID the next [`Self::insert`] will use.
    pub fn next_id(&self) -> u32 {
        self.next_id
    }

    pub fn insert(&mut self, item: InFlight) -> u32 {
        let id = self.next_id;
        self.slots[id as usize] = Some(item);
        self.next_id = (id + 1) % self.slots.len() as u32;
        id
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut InFlight> {
        self.slots.get_mut(id as usize).and_then(Option::as_mut)
    }

    /// Forget everything (work invalidated).
    pub fn clear(&mut self) {
        self.slots.iter_mut().for_each(|s| *s = None);
    }
}

/// Outcome of checking one reported nonce.
#[derive(Debug)]
pub enum NonceCheck {
    /// The hash has 32 leading zero bits. `share` is set when it also
    /// meets the task's share target.
    Valid {
        share: Option<Share>,
        hash_zeros: u32,
    },
    /// Same nonce reported twice for one work.
    Duplicate,
    /// Hash does not have 32 leading zero bits: a computation error.
    HardwareError,
    /// Work ID not in the registry (stale or never sent).
    UnknownWork,
}

/// Leading zero bits of a block hash read as a 256-bit number.
pub fn hash_leading_zeros(hash: &bitcoin::BlockHash) -> u32 {
    let bytes = hash.to_byte_array();
    let mut zeros = 0;
    // The most significant byte is last.
    for &b in bytes.iter().rev() {
        if b == 0 {
            zeros += 8;
        } else {
            zeros += b.leading_zeros();
            break;
        }
    }
    zeros
}

/// Verify `solution` against what was sent and build the share.
///
/// `chip_target` is the target matching the chips' ticket mask; a share's
/// expected work is the harder of it and the task's share target, as in
/// the BM13xx thread.
pub fn check_nonce(
    registry: &mut WorkRegistry,
    solution: &WorkSolution,
    chip_target: Target,
) -> NonceCheck {
    let Some(item) = registry.get_mut(solution.work_id) else {
        return NonceCheck::UnknownWork;
    };
    let key = (solution.nonce, solution.midstate_idx);
    if item.seen.contains(&key) {
        return NonceCheck::Duplicate;
    }
    item.seen.push(key);
    let Some(header) = item.header(solution.midstate_idx as usize, solution.nonce) else {
        return NonceCheck::HardwareError;
    };
    let hash = header.block_hash();
    let hash_zeros = hash_leading_zeros(&hash);
    if hash_zeros < 32 {
        return NonceCheck::HardwareError;
    }
    let task = &item.task;
    let share = task.share_target.is_met_by(hash).then(|| {
        let expected_work: Work = std::cmp::max(chip_target.to_work(), task.share_target.to_work());
        Share {
            nonce: solution.nonce,
            hash,
            version: header.version,
            ntime: item.ntime,
            extranonce: item.extranonce,
            expected_work,
        }
    });
    NonceCheck::Valid { share, hash_zeros }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::job_source::test_blocks::block_881423;
    use crate::job_source::{ExtranonceRange, JobTemplate, MerkleRootTemplate, VersionTemplate};
    use crate::types::Difficulty;
    use tokio::sync::mpsc;

    /// Block 881423's version keeps its rolled bits in the base except
    /// the lowest two, which the mask lets us roll. Work 0's midstate 3 is
    /// then exactly the mined header.
    pub(crate) const MASK2: u16 = 0x0003;

    pub(crate) fn block_task(mask: u16, share_diff: u64) -> (HashTask, mpsc::Receiver<Share>) {
        let full = block_881423::VERSION.to_consensus();
        let base = Version::from_consensus(full & !(i32::from(mask) << 13));
        let template = JobTemplate {
            id: "block-881423".into(),
            prev_blockhash: *block_881423::PREV_BLOCKHASH,
            version: VersionTemplate::new(base, GeneralPurposeBits::new(mask)).unwrap(),
            bits: *block_881423::BITS,
            share_target: Difficulty::from(share_diff).to_target(),
            time: block_881423::TIME,
            merkle_root: MerkleRootKind::Computed(MerkleRootTemplate {
                coinbase_prefix: block_881423::coinbase_prefix_bytes().to_vec(),
                extranonce_prefix: block_881423::extranonce_prefix_bytes().to_vec(),
                extranonce_range: ExtranonceRange::starting_at(block_881423::EXTRANONCE),
                coinbase_suffix: block_881423::coinbase_suffix_bytes().to_vec(),
                merkle_branches: block_881423::MERKLE_BRANCHES.clone(),
            }),
        };
        let (share_tx, share_rx) = mpsc::channel(16);
        let task = HashTask {
            template: Arc::new(template),
            extranonce_range: Some(ExtranonceRange::starting_at(block_881423::EXTRANONCE)),
            extranonce: Some(block_881423::EXTRANONCE),
            share_target: Difficulty::from(share_diff).to_target(),
            ntime: block_881423::TIME,
            share_tx,
        };
        (task, share_rx)
    }

    fn chip_target() -> Target {
        Difficulty::from(64u64).to_target()
    }

    #[test]
    fn deposit_enumerates_mask_values() {
        assert_eq!(deposit(0, 0xffff), 0);
        assert_eq!(deposit(5, 0xffff), 5);
        assert_eq!(deposit(1, 0b1010), 0b0010);
        assert_eq!(deposit(2, 0b1010), 0b1000);
        assert_eq!(deposit(3, 0b1010), 0b1010);
        assert_eq!(deposit(4, 0b1010), 0);
        assert_eq!(deposit(3, MASK2), 0x0003);
    }

    #[test]
    fn generated_work_reproduces_block_header() {
        let (task, _rx) = block_task(MASK2, 1);
        let mut generator = WorkGenerator::new(Arc::new(task), MidstateCount::FOUR).unwrap();
        let (frame, item) = generator.next_work(7).unwrap();
        assert_eq!(frame.work_id, 7);
        assert_eq!(frame.midstates.len(), 4);
        // Midstate 3 carries the block's real version.
        assert_eq!(item.versions[3], *block_881423::VERSION);
        assert_eq!(item.merkle_root, *block_881423::MERKLE_ROOT);
        // Second-chunk words straight from the real header bytes.
        let hb = block_881423::HEADER_BYTES;
        let le = |at: usize| u32::from_le_bytes(hb[at..at + 4].try_into().unwrap());
        assert_eq!(frame.merkle_tail, le(64));
        assert_eq!(frame.ntime, le(68));
        assert_eq!(frame.nbits, le(72));
        assert_eq!(frame.midstates[3], midstate(hb[..64].try_into().unwrap()));
        // All four midstates differ (distinct versions).
        for a in 0..4 {
            for b in a + 1..4 {
                assert_ne!(frame.midstates[a], frame.midstates[b]);
            }
        }
    }

    #[test]
    fn real_block_nonce_becomes_verified_share() {
        let (task, _rx) = block_task(MASK2, 1);
        let mut generator = WorkGenerator::new(Arc::new(task), MidstateCount::FOUR).unwrap();
        let mut registry = WorkRegistry::new(MidstateCount::FOUR, 114);
        let (_, item) = generator.next_work(registry.next_id()).unwrap();
        let id = registry.insert(item);
        assert_eq!(id, 114);
        let solution = WorkSolution {
            nonce: block_881423::NONCE,
            work_id: id,
            midstate_idx: 3,
            solution_idx: 0,
        };
        match check_nonce(&mut registry, &solution, chip_target()) {
            NonceCheck::Valid {
                share: Some(share),
                hash_zeros,
            } => {
                assert_eq!(share.hash, *block_881423::BLOCK_HASH);
                assert_eq!(share.nonce, block_881423::NONCE);
                assert_eq!(share.version, *block_881423::VERSION);
                assert_eq!(share.ntime, block_881423::TIME);
                assert_eq!(share.extranonce, Some(block_881423::EXTRANONCE));
                assert!(hash_zeros >= 70, "{hash_zeros}");
                assert_eq!(share.expected_work, chip_target().to_work());
            }
            other => panic!("expected a share, got {other:?}"),
        }
        // Reported again: duplicate.
        assert!(matches!(
            check_nonce(&mut registry, &solution, chip_target()),
            NonceCheck::Duplicate
        ));
    }

    #[test]
    fn wrong_nonce_or_midstate_is_a_hardware_error() {
        let (task, _rx) = block_task(MASK2, 1);
        let mut generator = WorkGenerator::new(Arc::new(task), MidstateCount::FOUR).unwrap();
        let mut registry = WorkRegistry::new(MidstateCount::FOUR, 0);
        let (_, item) = generator.next_work(0).unwrap();
        let id = registry.insert(item);
        let bad = |nonce, midstate_idx| WorkSolution {
            nonce,
            work_id: id,
            midstate_idx,
            solution_idx: 0,
        };
        // Right nonce, wrong midstate: the header no longer hashes low.
        assert!(matches!(
            check_nonce(&mut registry, &bad(block_881423::NONCE, 2), chip_target()),
            NonceCheck::HardwareError
        ));
        assert!(matches!(
            check_nonce(
                &mut registry,
                &bad(block_881423::NONCE ^ 1, 3),
                chip_target()
            ),
            NonceCheck::HardwareError
        ));
        assert!(matches!(
            check_nonce(&mut registry, &bad(0, 0), chip_target()),
            NonceCheck::HardwareError
        ));
        let unknown = WorkSolution {
            work_id: id + 1,
            ..bad(0, 0)
        };
        assert!(matches!(
            check_nonce(&mut registry, &unknown, chip_target()),
            NonceCheck::UnknownWork
        ));
        registry.clear();
        assert!(matches!(
            check_nonce(&mut registry, &bad(block_881423::NONCE, 3), chip_target()),
            NonceCheck::UnknownWork
        ));
    }

    #[test]
    fn valid_nonce_below_share_target_is_not_forwarded() {
        // Share difficulty far above the block hash's.
        let (task, _rx) = block_task(MASK2, u64::MAX / 2);
        let mut generator = WorkGenerator::new(Arc::new(task), MidstateCount::FOUR).unwrap();
        let mut registry = WorkRegistry::new(MidstateCount::FOUR, 0);
        let (_, item) = generator.next_work(0).unwrap();
        let id = registry.insert(item);
        let solution = WorkSolution {
            nonce: block_881423::NONCE,
            work_id: id,
            midstate_idx: 3,
            solution_idx: 0,
        };
        assert!(matches!(
            check_nonce(&mut registry, &solution, chip_target()),
            NonceCheck::Valid { share: None, .. }
        ));
    }

    #[test]
    fn generator_rolls_extranonce_then_ntime() {
        // Two rollable bits and four midstates: one work per merkle root.
        let (task, _rx) = block_task(MASK2, 1);
        let mut generator = WorkGenerator::new(Arc::new(task), MidstateCount::FOUR).unwrap();
        let (_, a) = generator.next_work(0).unwrap();
        let (_, b) = generator.next_work(1).unwrap();
        assert_ne!(a.extranonce, b.extranonce);
        assert_ne!(a.merkle_root, b.merkle_root);
        assert_eq!(a.ntime, b.ntime);
        assert_eq!(a.versions, b.versions);

        // Fixed merkle root: rolls ntime instead.
        let (mut task, _rx) = block_task(MASK2, 1);
        let mut template = (*task.template).clone();
        template.merkle_root = MerkleRootKind::Fixed(*block_881423::MERKLE_ROOT);
        task.template = Arc::new(template);
        task.extranonce = None;
        task.extranonce_range = None;
        let mut generator = WorkGenerator::new(Arc::new(task), MidstateCount::FOUR).unwrap();
        let (_, a) = generator.next_work(0).unwrap();
        let (_, b) = generator.next_work(1).unwrap();
        assert_eq!(b.ntime, a.ntime + 1);
        assert_eq!(a.merkle_root, b.merkle_root);
    }

    #[test]
    fn generator_uses_full_mask_before_moving_on() {
        let (task, _rx) = block_task(0x00f0, 1);
        let mut generator = WorkGenerator::new(Arc::new(task), MidstateCount::FOUR).unwrap();
        let mut seen = std::collections::HashSet::new();
        let (_, first) = generator.next_work(0).unwrap();
        first.versions.iter().for_each(|v| assert!(seen.insert(*v)));
        // 4 rollable bits = 16 versions = 4 works per root.
        for id in 1..4 {
            let (_, w) = generator.next_work(id).unwrap();
            assert_eq!(w.merkle_root, first.merkle_root);
            w.versions.iter().for_each(|v| assert!(seen.insert(*v)));
        }
        assert_eq!(seen.len(), 16);
        let (_, next) = generator.next_work(4).unwrap();
        assert_ne!(next.merkle_root, first.merkle_root);
    }

    #[test]
    fn rejects_jobs_without_enough_version_bits() {
        let (task, _rx) = block_task(0x0001, 1);
        let err = WorkGenerator::new(Arc::new(task.clone()), MidstateCount::FOUR)
            .err()
            .unwrap();
        assert!(err.to_string().contains("MUJINA_S9_MIDSTATES=1"));
        // A single midstate works without rolling.
        assert!(WorkGenerator::new(Arc::new(task), MidstateCount::ONE).is_ok());
    }

    #[test]
    fn registry_wraps_ids() {
        let (task, _rx) = block_task(MASK2, 1);
        let task = Arc::new(task);
        let mut generator = WorkGenerator::new(Arc::clone(&task), MidstateCount::FOUR).unwrap();
        let mut registry = WorkRegistry::new(MidstateCount::FOUR, 0x3fff);
        let (_, item) = generator.next_work(0x3fff).unwrap();
        assert_eq!(registry.insert(item.clone()), 0x3fff);
        assert_eq!(registry.next_id(), 0);
        assert_eq!(registry.insert(item), 0);
    }
}

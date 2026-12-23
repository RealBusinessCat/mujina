//! Primary/fallback pool failover.
//!
//! [`FailoverSource`] sits between two job sources (normally two Stratum v1
//! sources) and the scheduler. Both pools stay connected so the standby
//! pool always has fresh work, but only the *active* pool's jobs reach the
//! scheduler:
//!
//! - **Failover:** when the primary has had no usable work (it never
//!   connected, or it disconnected and sent `ClearJobs`) for
//!   [`FailoverPolicy::failover_after`] and the fallback has work, the
//!   fallback becomes active.
//! - **Failback:** once the primary has delivered work continuously for
//!   [`FailoverPolicy::failback_after`], it becomes active again, so a
//!   flapping primary cannot bounce the miner back and forth.
//!
//! On every switch the scheduler first receives `ClearJobs` and then the
//! newly active pool's latest job, so no work from the old pool keeps
//! hashing. Shares are routed back to the pool that issued their job, and
//! share results from either pool are always forwarded.
//!
//! The decision logic lives in the pure [`FailoverState`] so it can be
//! tested without sockets or timers.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{JobTemplate, SourceCommand, SourceEvent};
use crate::tracing::prelude::*;

/// Default time without primary work before failing over.
pub const DEFAULT_FAILOVER_AFTER: Duration = Duration::from_secs(30);
/// Default time of continuous primary work before failing back.
pub const DEFAULT_FAILBACK_AFTER: Duration = Duration::from_secs(120);
/// Recent job ids remembered per pool for share routing.
const RECENT_JOB_IDS: usize = 64;
/// How often the switch decision is re-evaluated without events.
const DECISION_TICK: Duration = Duration::from_secs(2);

/// Which configured pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PoolRole {
    Primary,
    Fallback,
}

impl PoolRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Fallback => "fallback",
        }
    }
}

/// Switch timing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FailoverPolicy {
    pub failover_after: Duration,
    pub failback_after: Duration,
}

impl Default for FailoverPolicy {
    fn default() -> Self {
        Self {
            failover_after: DEFAULT_FAILOVER_AFTER,
            failback_after: DEFAULT_FAILBACK_AFTER,
        }
    }
}

/// Pure failover decision state.
#[derive(Clone, Debug)]
pub struct FailoverState {
    policy: FailoverPolicy,
    active: PoolRole,
    /// Since when the primary has had work (None while it has none).
    primary_up_since: Option<Instant>,
    /// Since when the primary has had no work (None while it has some).
    primary_down_since: Option<Instant>,
    fallback_up: bool,
}

impl FailoverState {
    /// Start on the primary, which has no work yet.
    pub fn new(policy: FailoverPolicy, now: Instant) -> Self {
        Self {
            policy,
            active: PoolRole::Primary,
            primary_up_since: None,
            primary_down_since: Some(now),
            fallback_up: false,
        }
    }

    pub fn active(&self) -> PoolRole {
        self.active
    }

    /// A pool delivered a job.
    pub fn job_received(&mut self, pool: PoolRole, now: Instant) {
        match pool {
            PoolRole::Primary => {
                self.primary_up_since.get_or_insert(now);
                self.primary_down_since = None;
            }
            PoolRole::Fallback => self.fallback_up = true,
        }
    }

    /// A pool lost its work (disconnected).
    pub fn jobs_cleared(&mut self, pool: PoolRole, now: Instant) {
        match pool {
            PoolRole::Primary => {
                self.primary_up_since = None;
                self.primary_down_since.get_or_insert(now);
            }
            PoolRole::Fallback => self.fallback_up = false,
        }
    }

    /// Decide whether to switch; returns the newly active pool on a switch.
    pub fn decide(&mut self, now: Instant) -> Option<PoolRole> {
        let next = match self.active {
            PoolRole::Primary => {
                let down_long = self.primary_down_since.is_some_and(|t| {
                    now.saturating_duration_since(t) >= self.policy.failover_after
                });
                (down_long && self.fallback_up).then_some(PoolRole::Fallback)
            }
            PoolRole::Fallback => {
                let up_long = self.primary_up_since.is_some_and(|t| {
                    now.saturating_duration_since(t) >= self.policy.failback_after
                });
                // Also fail back at once if the fallback itself is gone and
                // the primary has any work at all.
                let fallback_gone = !self.fallback_up && self.primary_up_since.is_some();
                (up_long || fallback_gone).then_some(PoolRole::Primary)
            }
        };
        if let Some(p) = next {
            self.active = p;
        }
        next
    }
}

/// Public failover status for the API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverStatus {
    pub active: PoolRole,
    pub primary_url: String,
    pub fallback_url: String,
    pub fallback_user: String,
    /// Number of switches since the daemon started.
    pub switches: u64,
    /// True while the primary pool is delivering work.
    pub primary_has_work: bool,
    /// True while the fallback pool is delivering work.
    pub fallback_has_work: bool,
}

static STATUS: Mutex<Option<FailoverStatus>> = Mutex::new(None);

fn set_status(f: impl FnOnce(&mut Option<FailoverStatus>)) {
    let mut g = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut g);
}

/// Current failover status, or None when no fallback pool is configured.
pub fn status() -> Option<FailoverStatus> {
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// One side of the failover: a pool's event stream and command sink.
pub struct PoolLink {
    pub event_rx: mpsc::Receiver<SourceEvent>,
    pub command_tx: mpsc::Sender<SourceCommand>,
}

/// Recent job ids issued by one pool.
#[derive(Default)]
struct RecentJobs(VecDeque<String>);

impl RecentJobs {
    fn push(&mut self, id: &str) {
        if self.0.iter().any(|j| j == id) {
            return;
        }
        self.0.push_back(id.to_string());
        while self.0.len() > RECENT_JOB_IDS {
            self.0.pop_front();
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.0.iter().any(|j| j == id)
    }
}

/// Job source that fails over from a primary to a fallback pool.
pub struct FailoverSource {
    primary: PoolLink,
    fallback: PoolLink,
    outer_event_tx: mpsc::Sender<SourceEvent>,
    outer_cmd_rx: mpsc::Receiver<SourceCommand>,
    shutdown: CancellationToken,
    state: FailoverState,
    latest: [Option<JobTemplate>; 2],
    recent: [RecentJobs; 2],
}

fn idx(pool: PoolRole) -> usize {
    match pool {
        PoolRole::Primary => 0,
        PoolRole::Fallback => 1,
    }
}

impl FailoverSource {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        primary: PoolLink,
        fallback: PoolLink,
        outer_event_tx: mpsc::Sender<SourceEvent>,
        outer_cmd_rx: mpsc::Receiver<SourceCommand>,
        shutdown: CancellationToken,
        policy: FailoverPolicy,
        primary_url: String,
        fallback_url: String,
        fallback_user: String,
    ) -> Self {
        set_status(|s| {
            *s = Some(FailoverStatus {
                active: PoolRole::Primary,
                primary_url,
                fallback_url,
                fallback_user,
                switches: 0,
                primary_has_work: false,
                fallback_has_work: false,
            })
        });
        Self {
            primary,
            fallback,
            outer_event_tx,
            outer_cmd_rx,
            shutdown,
            state: FailoverState::new(policy, Instant::now()),
            latest: [None, None],
            recent: [RecentJobs::default(), RecentJobs::default()],
        }
    }

    /// Forward events from the active pool until shutdown.
    ///
    /// If one pool's source ends unexpectedly, that pool is treated as down
    /// and the other keeps mining; the loop only ends on shutdown or when the
    /// scheduler side goes away.
    pub async fn run(mut self) -> anyhow::Result<()> {
        let mut tick = tokio::time::interval(DECISION_TICK);
        let mut primary_open = true;
        let mut fallback_open = true;
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break,
                ev = self.primary.event_rx.recv(), if primary_open => match ev {
                    Some(ev) => self.on_event(PoolRole::Primary, ev).await?,
                    None => {
                        primary_open = false;
                        self.on_source_gone(PoolRole::Primary).await?;
                    }
                },
                ev = self.fallback.event_rx.recv(), if fallback_open => match ev {
                    Some(ev) => self.on_event(PoolRole::Fallback, ev).await?,
                    None => {
                        fallback_open = false;
                        self.on_source_gone(PoolRole::Fallback).await?;
                    }
                },
                cmd = self.outer_cmd_rx.recv() => match cmd {
                    Some(cmd) => self.on_command(cmd).await,
                    None => break,
                },
                _ = tick.tick() => self.maybe_switch().await?,
            }
        }
        Ok(())
    }

    /// A pool source ended: mark that pool as having no work.
    async fn on_source_gone(&mut self, pool: PoolRole) -> anyhow::Result<()> {
        warn!(
            pool = pool.as_str(),
            "Pool source ended; treating pool as down."
        );
        self.on_event(pool, SourceEvent::ClearJobs).await
    }

    async fn on_event(&mut self, pool: PoolRole, ev: SourceEvent) -> anyhow::Result<()> {
        let now = Instant::now();
        let active = self.state.active() == pool;
        // Track whether each pool currently has work, for the status feed.
        let has_work = match &ev {
            SourceEvent::UpdateJob(_) | SourceEvent::ReplaceJob(_) => Some(true),
            SourceEvent::ClearJobs => Some(false),
            SourceEvent::ShareResult(_) => None,
        };
        if let Some(has_work) = has_work {
            set_status(|s| {
                if let Some(s) = s.as_mut() {
                    match pool {
                        PoolRole::Primary => s.primary_has_work = has_work,
                        PoolRole::Fallback => s.fallback_has_work = has_work,
                    }
                }
            });
        }
        match ev {
            SourceEvent::UpdateJob(job) => {
                self.state.job_received(pool, now);
                self.recent[idx(pool)].push(&job.id);
                self.latest[idx(pool)] = Some(job.clone());
                if active {
                    self.outer_event_tx
                        .send(SourceEvent::UpdateJob(job))
                        .await?;
                }
            }
            SourceEvent::ReplaceJob(job) => {
                self.state.job_received(pool, now);
                self.recent[idx(pool)].push(&job.id);
                self.latest[idx(pool)] = Some(job.clone());
                if active {
                    self.outer_event_tx
                        .send(SourceEvent::ReplaceJob(job))
                        .await?;
                }
            }
            SourceEvent::ClearJobs => {
                self.state.jobs_cleared(pool, now);
                self.latest[idx(pool)] = None;
                if active {
                    self.outer_event_tx.send(SourceEvent::ClearJobs).await?;
                }
            }
            // Results belong to shares already submitted; always count them.
            SourceEvent::ShareResult(r) => {
                self.outer_event_tx
                    .send(SourceEvent::ShareResult(r))
                    .await?;
            }
        }
        self.maybe_switch().await
    }

    async fn maybe_switch(&mut self) -> anyhow::Result<()> {
        let Some(next) = self.state.decide(Instant::now()) else {
            return Ok(());
        };
        warn!(
            active = next.as_str(),
            "Pool failover: switching active pool."
        );
        set_status(|s| {
            if let Some(s) = s.as_mut() {
                s.active = next;
                s.switches += 1;
            }
        });
        self.outer_event_tx.send(SourceEvent::ClearJobs).await?;
        if let Some(job) = self.latest[idx(next)].clone() {
            self.outer_event_tx
                .send(SourceEvent::ReplaceJob(job))
                .await?;
        }
        Ok(())
    }

    async fn on_command(&mut self, cmd: SourceCommand) {
        match cmd {
            SourceCommand::SubmitShare(share) => {
                let active = self.state.active();
                let other = match active {
                    PoolRole::Primary => PoolRole::Fallback,
                    PoolRole::Fallback => PoolRole::Primary,
                };
                let target = if !self.recent[idx(active)].contains(&share.job_id)
                    && self.recent[idx(other)].contains(&share.job_id)
                {
                    other
                } else {
                    active
                };
                let tx = match target {
                    PoolRole::Primary => &self.primary.command_tx,
                    PoolRole::Fallback => &self.fallback.command_tx,
                };
                if tx.send(SourceCommand::SubmitShare(share)).await.is_err() {
                    warn!(pool = target.as_str(), "Pool source gone; share dropped.");
                }
            }
            SourceCommand::UpdateHashRate(rate) => {
                let _ = self
                    .primary
                    .command_tx
                    .send(SourceCommand::UpdateHashRate(rate))
                    .await;
                let _ = self
                    .fallback
                    .command_tx
                    .send(SourceCommand::UpdateHashRate(rate))
                    .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> FailoverPolicy {
        FailoverPolicy {
            failover_after: Duration::from_secs(30),
            failback_after: Duration::from_secs(120),
        }
    }

    fn job(id: &str) -> JobTemplate {
        use crate::job_source::{GeneralPurposeBits, MerkleRootKind, VersionTemplate};
        use bitcoin::block::Version;
        use bitcoin::hashes::Hash;
        use bitcoin::pow::{CompactTarget, Target};
        JobTemplate {
            id: id.to_string(),
            prev_blockhash: bitcoin::BlockHash::all_zeros(),
            version: VersionTemplate::new(
                Version::from_consensus(0x2000_0000),
                GeneralPurposeBits::none(),
            )
            .unwrap(),
            bits: CompactTarget::from_consensus(0x1d00_ffff),
            share_target: Target::MAX,
            time: 0,
            merkle_root: MerkleRootKind::Fixed(bitcoin::TxMerkleNode::all_zeros()),
        }
    }

    fn share(job_id: &str) -> super::super::Share {
        super::super::Share {
            job_id: job_id.to_string(),
            nonce: 1,
            time: 0,
            version: bitcoin::block::Version::from_consensus(0x2000_0000),
            extranonce: None,
        }
    }

    #[tokio::test]
    async fn source_switches_pools_and_routes_shares() {
        let (p_ev_tx, p_ev_rx) = mpsc::channel(16);
        let (p_cmd_tx, mut p_cmd_rx) = mpsc::channel(16);
        let (f_ev_tx, f_ev_rx) = mpsc::channel(16);
        let (f_cmd_tx, mut f_cmd_rx) = mpsc::channel(16);
        let (out_ev_tx, mut out_ev_rx) = mpsc::channel(16);
        let (out_cmd_tx, out_cmd_rx) = mpsc::channel(16);
        let shutdown = CancellationToken::new();
        let src = FailoverSource::new(
            PoolLink {
                event_rx: p_ev_rx,
                command_tx: p_cmd_tx,
            },
            PoolLink {
                event_rx: f_ev_rx,
                command_tx: f_cmd_tx,
            },
            out_ev_tx,
            out_cmd_rx,
            shutdown.clone(),
            FailoverPolicy {
                failover_after: Duration::ZERO,
                failback_after: Duration::ZERO,
            },
            "stratum+tcp://main.example:3333".into(),
            "stratum+tcp://backup.example:3333".into(),
            "backup.worker".into(),
        );
        let handle = tokio::spawn(src.run());

        // Primary never connected: the fallback's first job takes over.
        f_ev_tx
            .send(SourceEvent::ReplaceJob(job("fb-1")))
            .await
            .unwrap();
        assert!(matches!(
            out_ev_rx.recv().await,
            Some(SourceEvent::ClearJobs)
        ));
        assert!(
            matches!(out_ev_rx.recv().await, Some(SourceEvent::ReplaceJob(j)) if j.id == "fb-1")
        );
        assert_eq!(status().unwrap().active, PoolRole::Fallback);

        out_cmd_tx
            .send(SourceCommand::SubmitShare(share("fb-1")))
            .await
            .unwrap();
        assert!(
            matches!(f_cmd_rx.recv().await, Some(SourceCommand::SubmitShare(s)) if s.job_id == "fb-1")
        );

        // Primary comes back: fail back, and a late fallback share still goes home.
        p_ev_tx
            .send(SourceEvent::ReplaceJob(job("p-1")))
            .await
            .unwrap();
        assert!(matches!(
            out_ev_rx.recv().await,
            Some(SourceEvent::ClearJobs)
        ));
        assert!(
            matches!(out_ev_rx.recv().await, Some(SourceEvent::ReplaceJob(j)) if j.id == "p-1")
        );
        out_cmd_tx
            .send(SourceCommand::SubmitShare(share("fb-1")))
            .await
            .unwrap();
        assert!(matches!(
            f_cmd_rx.recv().await,
            Some(SourceCommand::SubmitShare(_))
        ));
        out_cmd_tx
            .send(SourceCommand::SubmitShare(share("p-1")))
            .await
            .unwrap();
        assert!(
            matches!(p_cmd_rx.recv().await, Some(SourceCommand::SubmitShare(s)) if s.job_id == "p-1")
        );
        assert_eq!(status().unwrap().active, PoolRole::Primary);

        shutdown.cancel();
        handle.await.unwrap().unwrap();
    }

    #[test]
    fn stays_on_healthy_primary() {
        let t0 = Instant::now();
        let mut s = FailoverState::new(policy(), t0);
        s.job_received(PoolRole::Primary, t0 + Duration::from_secs(2));
        s.job_received(PoolRole::Fallback, t0 + Duration::from_secs(2));
        assert_eq!(s.decide(t0 + Duration::from_secs(600)), None);
        assert_eq!(s.active(), PoolRole::Primary);
    }

    #[test]
    fn fails_over_only_after_grace_and_only_to_a_live_fallback() {
        let t0 = Instant::now();
        let mut s = FailoverState::new(policy(), t0);
        // Primary never connects; fallback has no work yet either.
        assert_eq!(s.decide(t0 + Duration::from_secs(60)), None);
        s.job_received(PoolRole::Fallback, t0 + Duration::from_secs(61));
        assert_eq!(
            s.decide(t0 + Duration::from_secs(61)),
            Some(PoolRole::Fallback)
        );

        // Primary up then drops: wait the full grace period.
        let mut s = FailoverState::new(policy(), t0);
        s.job_received(PoolRole::Primary, t0);
        s.job_received(PoolRole::Fallback, t0);
        s.jobs_cleared(PoolRole::Primary, t0 + Duration::from_secs(100));
        assert_eq!(s.decide(t0 + Duration::from_secs(129)), None);
        // A quick reconnect inside the grace period cancels the failover.
        s.job_received(PoolRole::Primary, t0 + Duration::from_secs(110));
        assert_eq!(s.decide(t0 + Duration::from_secs(140)), None);
        s.jobs_cleared(PoolRole::Primary, t0 + Duration::from_secs(150));
        assert_eq!(
            s.decide(t0 + Duration::from_secs(180)),
            Some(PoolRole::Fallback)
        );
    }

    #[test]
    fn fails_back_after_primary_is_stable() {
        let t0 = Instant::now();
        let mut s = FailoverState::new(policy(), t0);
        s.job_received(PoolRole::Fallback, t0);
        assert_eq!(
            s.decide(t0 + Duration::from_secs(30)),
            Some(PoolRole::Fallback)
        );
        s.job_received(PoolRole::Primary, t0 + Duration::from_secs(40));
        assert_eq!(
            s.decide(t0 + Duration::from_secs(100)),
            None,
            "not stable yet"
        );
        // Flap resets the stability clock.
        s.jobs_cleared(PoolRole::Primary, t0 + Duration::from_secs(120));
        s.job_received(PoolRole::Primary, t0 + Duration::from_secs(130));
        assert_eq!(s.decide(t0 + Duration::from_secs(200)), None);
        assert_eq!(
            s.decide(t0 + Duration::from_secs(250)),
            Some(PoolRole::Primary)
        );
    }

    #[test]
    fn fails_back_at_once_if_fallback_dies_and_primary_has_work() {
        let t0 = Instant::now();
        let mut s = FailoverState::new(policy(), t0);
        s.job_received(PoolRole::Fallback, t0);
        assert_eq!(
            s.decide(t0 + Duration::from_secs(30)),
            Some(PoolRole::Fallback)
        );
        s.jobs_cleared(PoolRole::Fallback, t0 + Duration::from_secs(40));
        assert_eq!(
            s.decide(t0 + Duration::from_secs(41)),
            None,
            "primary has no work"
        );
        s.job_received(PoolRole::Primary, t0 + Duration::from_secs(45));
        assert_eq!(
            s.decide(t0 + Duration::from_secs(45)),
            Some(PoolRole::Primary)
        );
    }

    #[test]
    fn recent_jobs_are_bounded_and_deduplicated() {
        let mut r = RecentJobs::default();
        for i in 0..(RECENT_JOB_IDS + 10) {
            r.push(&i.to_string());
            r.push(&i.to_string());
        }
        assert_eq!(r.0.len(), RECENT_JOB_IDS);
        assert!(!r.contains("0"));
        assert!(r.contains(&(RECENT_JOB_IDS + 9).to_string()));
    }
}

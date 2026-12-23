// SPDX-License-Identifier: GPL-3.0-or-later

//! Stratum V2 job source.
//!
//! Connects to a Stratum V2 pool over the Noise NX encrypted transport,
//! opens an extended mining channel, and turns the pool's extended jobs into
//! [JobTemplate]s for the scheduler. An extended channel is required because
//! the scheduler mines by rolling the extranonce, and drops the header-only
//! jobs of a standard channel.
//!
//! Job flow:
//! - a NewExtendedMiningJob with min_ntime set is mined immediately;
//! - a NewExtendedMiningJob without min_ntime is a future job, cached until
//!   SetNewPrevHash names it, which starts a new block;
//! - SetTarget changes the share target of the current job.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use bitcoin::block::Version;
use bitcoin::hashes::Hash;
use bitcoin::pow::{CompactTarget, Target};
use stratum_core::binary_sv2::{B032, Str0255, U256};
use stratum_core::common_messages_sv2::{Protocol, SetupConnection};
use stratum_core::mining_sv2::{OpenExtendedMiningChannel, SubmitSharesExtended, UpdateChannel};
use stratum_core::parsers_sv2::{AnyMessage, CommonMessages, Mining};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::stratum_v2::messages::{PoolMessage, parse_frame, send_message};
use crate::stratum_v2::transport::{Frame, Sv2Reader, Sv2Writer, connect};
use crate::stratum_v2::url::{AuthorityKey, Sv2Url};
use crate::tracing::prelude::*;
use crate::types::HashRate;

use super::{
    ExtranonceRange, GeneralPurposeBits, JobTemplate, MerkleRootKind, MerkleRootTemplate, Share,
    ShareResult, SourceCommand, SourceEvent, VersionTemplate,
};

/// BIP320 version rolling mask.
const VERSION_ROLLING_MASK: u32 = 0x1fff_e000;
/// SetupConnection flag: the client requires version rolling.
const SETUP_FLAG_REQUIRES_VERSION_ROLLING: u32 = 0b100;
/// Smallest extranonce the channel asks for, in bytes.
const MIN_EXTRANONCE_SIZE: u16 = 8;
/// Future jobs kept while waiting for SetNewPrevHash.
const MAX_FUTURE_JOBS: usize = 16;
/// Shares kept while waiting for the pool's verdict.
const MAX_PENDING_SHARES: usize = 4096;
/// Jobs remembered from earlier blocks, to report late shares as stale.
const MAX_OLD_JOBS: usize = 64;

const STABLE_CONNECTION_THRESHOLD: Duration = Duration::from_secs(60);
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(60);
/// Recycle the connection if the pool sends nothing for this long.
/// Timed from the last frame received; our own sends do not reset it.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// Once the pool has sent work, recycle the connection if it sends no new
/// job and accepts no share for this long. Stratum V1 uses a 2-minute job
/// gap, but an SV2 pool may legitimately keep one job (rolling ntime)
/// until the next block, so an accepted share also counts as proof that
/// the current work is still good. Recycling sends ClearJobs, which lets
/// the failover move to the fallback pool.
const MAX_WORK_GAP: Duration = Duration::from_secs(5 * 60);

/// Stratum V2 pool settings.
#[derive(Clone, Debug)]
pub struct Sv2PoolConfig {
    /// Pool URL as configured.
    pub url: String,
    /// Parsed URL (address and optional inline authority key).
    pub parsed: Sv2Url,
    /// Worker name sent as user_identity.
    pub user_identity: String,
    /// Authority key from the environment, used when the URL has none.
    pub authority_key: Option<AuthorityKey>,
}

impl Sv2PoolConfig {
    /// The authority key to verify the pool with: the URL's key wins.
    pub fn effective_authority_key(&self) -> Option<AuthorityKey> {
        self.parsed.authority_key.or(self.authority_key)
    }
}

/// Converts an SV2 U256 (32 bytes, little-endian) to a Bitcoin target.
pub fn u256_to_target(value: &U256<'_>) -> Result<Target> {
    let bytes: [u8; 32] = value
        .as_bytes()
        .try_into()
        .map_err(|_| anyhow!("SV2 target is not 32 bytes"))?;
    Ok(Target::from_le_bytes(bytes))
}

fn u256_to_array(value: &U256<'_>) -> Result<[u8; 32]> {
    value
        .as_bytes()
        .try_into()
        .map_err(|_| anyhow!("SV2 hash is not 32 bytes"))
}

/// Classify a SubmitSharesError code.
pub fn classify_sv2_share_error(code: &str) -> ShareResult {
    match code {
        "stale-share" | "invalid-job-id" => ShareResult::Stale,
        _ => ShareResult::Rejected,
    }
}

/// An extended job received from the pool.
#[derive(Clone, Debug)]
struct ExtendedJob {
    job_id: u32,
    version: u32,
    version_rolling_allowed: bool,
    merkle_path: Vec<[u8; 32]>,
    coinbase_prefix: Vec<u8>,
    coinbase_suffix: Vec<u8>,
    min_ntime: Option<u32>,
}

/// Chain tip from the latest SetNewPrevHash.
#[derive(Clone, Copy, Debug)]
struct ChainTip {
    prev_hash: [u8; 32],
    nbits: u32,
    min_ntime: u32,
}

/// State of one connection.
#[derive(Debug, Default)]
struct Session {
    channel_id: Option<u32>,
    extranonce_prefix: Vec<u8>,
    extranonce_size: usize,
    target: Option<Target>,
    tip: Option<ChainTip>,
    future_jobs: BTreeMap<u32, ExtendedJob>,
    current_job: Option<ExtendedJob>,
    /// Job ids from earlier blocks.
    old_jobs: VecDeque<u32>,
    next_sequence: u32,
    /// Submitted shares awaiting a verdict, by sequence number.
    pending: BTreeMap<u32, u32>,
    /// When the pool last sent a usable job or accepted a share; None until
    /// the first usable job.
    last_work: Option<Instant>,
}

/// When the connection must be recycled, and why: no frame at all for
/// READ_IDLE_TIMEOUT, or, once work has arrived, no fresh work for
/// MAX_WORK_GAP.
fn liveness_deadline(
    last_rx: Instant,
    last_work: Option<Instant>,
) -> (Instant, &'static str, Duration) {
    let idle = last_rx + READ_IDLE_TIMEOUT;
    match last_work.map(|t| t + MAX_WORK_GAP) {
        Some(work) if work < idle => (work, "no new job or accepted share from pool", MAX_WORK_GAP),
        _ => (idle, "no message from pool", READ_IDLE_TIMEOUT),
    }
}

impl Session {
    /// ntime to mine a job with: its own min_ntime, else the tip's.
    fn job_ntime(&self, job: &ExtendedJob) -> u32 {
        job.min_ntime
            .or(self.tip.map(|t| t.min_ntime))
            .unwrap_or_default()
    }

    /// Builds a job template for an extended job on the current chain tip.
    fn template(&self, job: &ExtendedJob) -> Result<JobTemplate> {
        let tip = self.tip.ok_or_else(|| anyhow!("no SetNewPrevHash yet"))?;
        let target = self.target.ok_or_else(|| anyhow!("no share target yet"))?;
        let extranonce_range = ExtranonceRange::full(self.extranonce_size)?;
        let mask = if job.version_rolling_allowed {
            GeneralPurposeBits::from_mask(VERSION_ROLLING_MASK)
        } else {
            GeneralPurposeBits::none()
        };
        // Pools may set the rolling bits to anything; when rolling is
        // allowed, clear them from the base version.
        let base_version = if job.version_rolling_allowed {
            job.version & !VERSION_ROLLING_MASK
        } else {
            job.version
        };
        let merkle = MerkleRootTemplate {
            coinbase_prefix: job.coinbase_prefix.clone(),
            extranonce_prefix: self.extranonce_prefix.clone(),
            extranonce_range,
            coinbase_suffix: job.coinbase_suffix.clone(),
            merkle_branches: job
                .merkle_path
                .iter()
                .map(|h| bitcoin::TxMerkleNode::from_byte_array(*h))
                .collect(),
        };
        // Drop jobs whose coinbase cannot be parsed before they reach hardware.
        merkle
            .compute_merkle_root(&extranonce_range.start())
            .map_err(|e| anyhow!("job coinbase does not parse: {e}"))?;

        Ok(JobTemplate {
            id: job.job_id.to_string(),
            prev_blockhash: bitcoin::BlockHash::from_byte_array(tip.prev_hash),
            version: VersionTemplate::new(Version::from_consensus(base_version as i32), mask)?,
            bits: CompactTarget::from_consensus(tip.nbits),
            share_target: target,
            time: self.job_ntime(job),
            merkle_root: MerkleRootKind::Computed(merkle),
        })
    }

    fn remember_old_job(&mut self, job_id: u32) {
        self.old_jobs.push_back(job_id);
        while self.old_jobs.len() > MAX_OLD_JOBS {
            self.old_jobs.pop_front();
        }
    }
}

/// Stratum V2 job source.
pub struct StratumV2Source {
    config: Sv2PoolConfig,
    event_tx: mpsc::Sender<SourceEvent>,
    command_rx: mpsc::Receiver<SourceCommand>,
    shutdown: CancellationToken,
    expected_hashrate: HashRate,
}

enum Outcome {
    Shutdown,
    Disconnected,
}

impl StratumV2Source {
    pub fn new(
        config: Sv2PoolConfig,
        command_rx: mpsc::Receiver<SourceCommand>,
        event_tx: mpsc::Sender<SourceEvent>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            config,
            event_tx,
            command_rx,
            shutdown,
            expected_hashrate: HashRate::default(),
        }
    }

    /// Human-readable name: the pool host:port.
    pub fn name(&self) -> String {
        self.config.parsed.address.clone()
    }

    /// Connect, mine, and reconnect with exponential backoff until shutdown.
    pub async fn run(mut self) -> Result<()> {
        info!(pool = %self.config.url, "Waiting for hash threads before connecting");
        loop {
            tokio::select! {
                Some(cmd) = self.command_rx.recv() => {
                    if let SourceCommand::UpdateHashRate(rate) = cmd {
                        self.expected_hashrate = rate;
                        if !rate.is_zero() {
                            break;
                        }
                    }
                }
                _ = self.shutdown.cancelled() => return Ok(()),
            }
        }

        let mut delay = INITIAL_RECONNECT_DELAY;
        loop {
            info!(pool = %self.config.url, "Connecting to Stratum V2 pool");
            let started = Instant::now();
            match self.connect_and_run().await {
                Outcome::Shutdown => return Ok(()),
                Outcome::Disconnected => {
                    if self.event_tx.send(SourceEvent::ClearJobs).await.is_err() {
                        return Ok(());
                    }
                    if started.elapsed() >= STABLE_CONNECTION_THRESHOLD {
                        delay = INITIAL_RECONNECT_DELAY;
                    }
                    info!(
                        pool = %self.config.url,
                        delay_secs = delay.as_secs_f64(),
                        "Reconnecting after backoff"
                    );
                    if self.backoff_wait(delay).await {
                        return Ok(());
                    }
                    delay = (delay * 2).min(MAX_RECONNECT_DELAY);
                }
            }
        }
    }

    /// Waits for the delay, remembering hashrate updates. True on shutdown.
    async fn backoff_wait(&mut self, delay: Duration) -> bool {
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => return false,
                Some(cmd) = self.command_rx.recv() => {
                    if let SourceCommand::UpdateHashRate(rate) = cmd {
                        self.expected_hashrate = rate;
                    }
                }
                _ = self.shutdown.cancelled() => return true,
            }
        }
    }

    /// One connection, from handshake to disconnect.
    async fn connect_and_run(&mut self) -> Outcome {
        let key = self.config.effective_authority_key();
        let (mut reader, mut writer) = tokio::select! {
            result = connect(&self.config.parsed.address, key) => match result {
                Ok(pair) => pair,
                Err(e) => {
                    warn!(pool = %self.config.url, error = %e, "Stratum V2 connection failed");
                    return Outcome::Disconnected;
                }
            },
            _ = self.shutdown.cancelled() => return Outcome::Shutdown,
        };

        match self.session_loop(&mut reader, &mut writer).await {
            Ok(outcome) => outcome,
            Err(e) => {
                warn!(pool = %self.config.url, error = %e, "Stratum V2 session ended");
                Outcome::Disconnected
            }
        }
    }

    async fn session_loop(
        &mut self,
        reader: &mut Sv2Reader,
        writer: &mut Sv2Writer,
    ) -> Result<Outcome> {
        let (host, port) = split_host_port(&self.config.parsed.address);
        let setup = SetupConnection {
            protocol: Protocol::MiningProtocol,
            min_version: 2,
            max_version: 2,
            flags: SETUP_FLAG_REQUIRES_VERSION_ROLLING,
            endpoint_host: Str0255::try_from(host).map_err(|_| anyhow!("pool host too long"))?,
            endpoint_port: port,
            vendor: Str0255::try_from("Mujina").expect("short string"),
            hardware_version: Str0255::try_from("Antminer S9").expect("short string"),
            firmware: Str0255::try_from("").expect("empty string"),
            device_id: Str0255::try_from("").expect("empty string"),
        };
        send_message(
            writer,
            AnyMessage::Common(CommonMessages::SetupConnection(setup)),
        )
        .await?;

        let mut session = Session::default();
        let mut setup_done = false;
        // Only frames from the pool move this clock, so a silent pool is
        // noticed even while we keep submitting shares.
        let mut last_rx = Instant::now();

        loop {
            let (deadline, why, limit) = liveness_deadline(last_rx, session.last_work);
            tokio::select! {
                read = reader.read_frame() => {
                    let mut frame: Frame = read?;
                    last_rx = Instant::now();
                    match parse_frame(&mut frame)? {
                        PoolMessage::Common(CommonMessages::SetupConnectionSuccess(_)) => {
                            if setup_done {
                                continue;
                            }
                            setup_done = true;
                            let max_target_bytes = Target::MAX.to_le_bytes();
                            let open = OpenExtendedMiningChannel {
                                request_id: 1,
                                user_identity: Str0255::try_from(self.config.user_identity.as_str())
                                    .map_err(|_| anyhow!("worker name too long"))?,
                                nominal_hash_rate: self.expected_hashrate.0 as f32,
                                max_target: U256::from(&max_target_bytes),
                                min_extranonce_size: MIN_EXTRANONCE_SIZE,
                            };
                            send_message(
                                writer,
                                AnyMessage::Mining(Mining::OpenExtendedMiningChannel(open)),
                            )
                            .await?;
                        }
                        PoolMessage::Common(CommonMessages::SetupConnectionError(e)) => {
                            bail!("pool rejected SetupConnection: {}", String::from_utf8_lossy(e.error_code.as_bytes()));
                        }
                        PoolMessage::Common(CommonMessages::Reconnect(r)) => {
                            // Never follow a pool-directed redirect to another
                            // host: a malicious pool could point us at internal
                            // addresses (CWE-918). Reconnect to the configured host.
                            warn!(
                                requested_port = r.new_port,
                                "Pool requested Reconnect; reconnecting to the configured pool instead"
                            );
                            return Ok(Outcome::Disconnected);
                        }
                        PoolMessage::Mining(m) => {
                            if !setup_done {
                                bail!("pool sent a mining message before SetupConnectionSuccess");
                            }
                            if self.handle_mining(&mut session, m, writer).await? {
                                return Ok(Outcome::Disconnected);
                            }
                        }
                        PoolMessage::Common(_) | PoolMessage::Other(_) => {
                            debug!("Ignoring unsupported SV2 message");
                        }
                    }
                }
                Some(cmd) = self.command_rx.recv() => {
                    match cmd {
                        SourceCommand::SubmitShare(share) => {
                            self.submit_share(&mut session, writer, share).await?;
                        }
                        SourceCommand::UpdateHashRate(rate) => {
                            self.expected_hashrate = rate;
                            if let Some(channel_id) = session.channel_id {
                                let max_target_bytes = Target::MAX.to_le_bytes();
                                let update = UpdateChannel {
                                    channel_id,
                                    nominal_hash_rate: rate.0 as f32,
                                    max_target: U256::from(&max_target_bytes),
                                };
                                send_message(writer, AnyMessage::Mining(Mining::UpdateChannel(update))).await?;
                            }
                        }
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    bail!("{why} for {} s", limit.as_secs());
                }
                _ = self.shutdown.cancelled() => return Ok(Outcome::Shutdown),
            }
        }
    }

    /// Handles a mining message. Returns true when the connection must close.
    async fn handle_mining(
        &mut self,
        session: &mut Session,
        msg: Mining<'_>,
        _writer: &mut Sv2Writer,
    ) -> Result<bool> {
        match msg {
            Mining::OpenExtendedMiningChannelSuccess(s) => {
                let size = usize::from(s.extranonce_size);
                if !(1..=32).contains(&size) {
                    bail!("pool granted an invalid extranonce size {size}");
                }
                session.channel_id = Some(s.channel_id);
                session.extranonce_prefix = s.extranonce_prefix.as_bytes().to_vec();
                session.extranonce_size = size;
                session.target = Some(u256_to_target(&s.target)?);
                info!(
                    pool = %self.config.url,
                    channel_id = s.channel_id,
                    extranonce_size = size,
                    "Opened extended mining channel."
                );
            }
            Mining::OpenMiningChannelError(e) => {
                bail!(
                    "pool refused the mining channel: {}",
                    String::from_utf8_lossy(e.error_code.as_bytes())
                );
            }
            Mining::OpenStandardMiningChannelSuccess(_) => {
                bail!("pool opened a standard channel; only extended channels are supported");
            }
            Mining::NewExtendedMiningJob(j) => {
                if Some(j.channel_id) != session.channel_id {
                    return Ok(false);
                }
                let mut merkle_path = Vec::new();
                for h in j.merkle_path.as_slice() {
                    merkle_path.push(u256_to_array(h)?);
                }
                let job = ExtendedJob {
                    job_id: j.job_id,
                    version: j.version,
                    version_rolling_allowed: j.version_rolling_allowed,
                    merkle_path,
                    coinbase_prefix: j.coinbase_tx_prefix.as_bytes().to_vec(),
                    coinbase_suffix: j.coinbase_tx_suffix.as_bytes().to_vec(),
                    min_ntime: j.ntime_start.into_inner(),
                };
                if job.min_ntime.is_none() {
                    if session.future_jobs.len() >= MAX_FUTURE_JOBS
                        && let Some(oldest) = session.future_jobs.keys().next().copied()
                    {
                        session.future_jobs.remove(&oldest);
                    }
                    session.future_jobs.insert(job.job_id, job);
                } else {
                    match session.template(&job) {
                        Ok(template) => {
                            session.current_job = Some(job);
                            session.last_work = Some(Instant::now());
                            self.event_tx.send(SourceEvent::UpdateJob(template)).await?;
                        }
                        Err(e) => {
                            warn!(job_id = job.job_id, error = %e, "Dropping unusable SV2 job")
                        }
                    }
                }
            }
            Mining::SetNewPrevHash(p) => {
                if Some(p.channel_id) != session.channel_id {
                    return Ok(false);
                }
                session.tip = Some(ChainTip {
                    prev_hash: u256_to_array(&p.prev_hash)?,
                    nbits: p.nbits,
                    min_ntime: p.ntime_start,
                });
                // Everything mined so far belongs to the previous block.
                if let Some(current) = session.current_job.take() {
                    session.remember_old_job(current.job_id);
                }
                let stale: Vec<u32> = session
                    .future_jobs
                    .keys()
                    .copied()
                    .filter(|id| *id != p.job_id)
                    .collect();
                for id in stale {
                    session.remember_old_job(id);
                }

                let Some(mut job) = session.future_jobs.remove(&p.job_id) else {
                    warn!(
                        job_id = p.job_id,
                        "SetNewPrevHash names an unknown future job"
                    );
                    self.event_tx.send(SourceEvent::ClearJobs).await?;
                    return Ok(false);
                };
                session.future_jobs.clear();
                job.min_ntime = Some(p.ntime_start);
                match session.template(&job) {
                    Ok(template) => {
                        session.current_job = Some(job);
                        session.last_work = Some(Instant::now());
                        self.event_tx
                            .send(SourceEvent::ReplaceJob(template))
                            .await?;
                    }
                    Err(e) => {
                        warn!(job_id = job.job_id, error = %e, "Dropping unusable SV2 job");
                        self.event_tx.send(SourceEvent::ClearJobs).await?;
                    }
                }
            }
            Mining::SetTarget(t) => {
                if Some(t.channel_id) != session.channel_id {
                    return Ok(false);
                }
                session.target = Some(u256_to_target(&t.target)?);
                self.resend_current(session).await?;
            }
            Mining::SetExtranoncePrefix(p) => {
                if Some(p.channel_id) != session.channel_id {
                    return Ok(false);
                }
                session.extranonce_prefix = p.extranonce_prefix.as_bytes().to_vec();
                self.resend_current(session).await?;
            }
            Mining::SubmitSharesSuccess(s) => {
                // The pool accepted shares up to last_sequence_number in one
                // batch; report each of them. An accepted share proves the
                // current work is still good (see MAX_WORK_GAP).
                session.last_work = Some(Instant::now());
                let done: Vec<u32> = session
                    .pending
                    .range(..=s.last_sequence_number)
                    .map(|(seq, _)| *seq)
                    .collect();
                for seq in done {
                    session.pending.remove(&seq);
                    self.event_tx
                        .send(SourceEvent::ShareResult(ShareResult::Accepted))
                        .await?;
                }
            }
            Mining::SubmitSharesError(e) => {
                let code = String::from_utf8_lossy(e.error_code.as_bytes()).into_owned();
                session.pending.remove(&e.sequence_number);
                let result = classify_sv2_share_error(&code);
                warn!(sequence = e.sequence_number, code = %code, "Share rejected by SV2 pool");
                self.event_tx.send(SourceEvent::ShareResult(result)).await?;
            }
            Mining::CloseChannel(c) => {
                warn!(reason = %String::from_utf8_lossy(c.reason_code.as_bytes()), "Pool closed the mining channel");
                return Ok(true);
            }
            _ => {
                debug!("Ignoring unsupported SV2 mining message");
            }
        }
        Ok(false)
    }

    /// Re-send the current job as an update after a target or prefix change.
    async fn resend_current(&mut self, session: &Session) -> Result<()> {
        if let Some(job) = &session.current_job
            && let Ok(template) = session.template(job)
        {
            self.event_tx.send(SourceEvent::UpdateJob(template)).await?;
        }
        Ok(())
    }

    async fn submit_share(
        &mut self,
        session: &mut Session,
        writer: &mut Sv2Writer,
        share: Share,
    ) -> Result<()> {
        let Some(channel_id) = session.channel_id else {
            return Ok(());
        };
        let Ok(job_id) = share.job_id.parse::<u32>() else {
            warn!(job_id = %share.job_id, "Share has a non-numeric job id; dropping");
            return Ok(());
        };
        if session.old_jobs.contains(&job_id) {
            // Mined on a previous block: the pool would reject it as stale.
            self.event_tx
                .send(SourceEvent::ShareResult(ShareResult::Stale))
                .await?;
            return Ok(());
        }
        let extranonce: Vec<u8> = share
            .extranonce
            .map(Vec::from)
            .unwrap_or_else(|| vec![0; session.extranonce_size]);

        session.next_sequence = session.next_sequence.wrapping_add(1);
        let sequence_number = session.next_sequence;
        let submit = SubmitSharesExtended {
            channel_id,
            sequence_number,
            job_id,
            nonce: share.nonce,
            ntime: share.time,
            version: share.version.to_consensus() as u32,
            extranonce: B032::try_from(extranonce.as_slice())
                .map_err(|_| anyhow!("extranonce too long"))?,
        };
        send_message(
            writer,
            AnyMessage::Mining(Mining::SubmitSharesExtended(submit)),
        )
        .await?;

        if session.pending.len() >= MAX_PENDING_SHARES
            && let Some(oldest) = session.pending.keys().next().copied()
        {
            session.pending.remove(&oldest);
        }
        session.pending.insert(sequence_number, job_id);
        Ok(())
    }
}

fn split_host_port(address: &str) -> (&str, u16) {
    match address.rsplit_once(':') {
        Some((host, port)) => (
            host.trim_start_matches('[').trim_end_matches(']'),
            port.parse().unwrap_or(0),
        ),
        None => (address, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stratum_v2::transport::accept_as_pool;
    use stratum_core::binary_sv2::{B064K, Seq0255, Sv2Option};
    use stratum_core::common_messages_sv2::SetupConnectionSuccess;
    use stratum_core::mining_sv2::{
        CloseChannel, NewExtendedMiningJob, OpenExtendedMiningChannelSuccess, SetExtranoncePrefix,
        SetNewPrevHash, SetTarget, SubmitSharesError, SubmitSharesSuccess,
    };
    use stratum_core::parsers_sv2::{AnyMessageOwned, CommonMessagesOwned, MiningOwned};
    use tokio::net::TcpListener;

    const CHANNEL: u32 = 7;

    fn keypair(seed: u8) -> (secp256k1::Keypair, AuthorityKey) {
        let secp = secp256k1::Secp256k1::new();
        let sk = secp256k1::SecretKey::from_slice(&[seed; 32]).unwrap();
        let kp = secp256k1::Keypair::from_secret_key(&secp, &sk);
        let (xonly, _) = kp.x_only_public_key();
        (kp, AuthorityKey(xonly))
    }

    /// Minimal coinbase split around a 4-byte prefix + 8-byte rollable extranonce.
    fn coinbase_parts() -> (Vec<u8>, Vec<u8>) {
        let mut prefix = hex_bytes(&format!("0200000001{}ffffffff{:02x}", "00".repeat(32), 12));
        prefix.truncate(prefix.len());
        // coinbase1 ends before the extranonce; prefix extranonce (4) is separate.
        let suffix = hex_bytes("ffffffff0000000000");
        (prefix, suffix)
    }

    fn hex_bytes(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn target_bytes(shift: u8) -> [u8; 32] {
        let mut b = [0u8; 32];
        b[31 - shift as usize] = 0xff;
        b
    }

    /// Mock pool connection after the Noise handshake.
    struct Pool {
        reader: Sv2Reader,
        writer: Sv2Writer,
    }

    impl Pool {
        async fn recv(&mut self) -> stratum_core::parsers_sv2::AnyMessageOwned {
            let mut frame = self.reader.read_frame().await.unwrap();
            let header = frame.header();
            AnyMessage::try_from((header, frame.payload()))
                .unwrap()
                .into_owned()
        }

        async fn send(&mut self, msg: AnyMessage<'_>) {
            send_message(&mut self.writer, msg).await.unwrap();
        }
    }

    async fn start_source(
        pool_key: secp256k1::Keypair,
        authority: Option<AuthorityKey>,
    ) -> (
        String,
        mpsc::Sender<SourceCommand>,
        mpsc::Receiver<SourceEvent>,
        CancellationToken,
        TcpListener,
    ) {
        let _ = pool_key;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let url = format!("sv2://{addr}");
        let (cmd_tx, cmd_rx) = mpsc::channel(10);
        let (event_tx, event_rx) = mpsc::channel(100);
        let shutdown = CancellationToken::new();
        let source = StratumV2Source::new(
            Sv2PoolConfig {
                url: url.clone(),
                parsed: crate::stratum_v2::url::parse_sv2_url(&url).unwrap(),
                user_identity: "worker.1".into(),
                authority_key: authority,
            },
            cmd_rx,
            event_tx,
            shutdown.clone(),
        );
        tokio::spawn(source.run());
        cmd_tx
            .send(SourceCommand::UpdateHashRate(HashRate(1_000_000_000_000)))
            .await
            .unwrap();
        (addr, cmd_tx, event_rx, shutdown, listener)
    }

    async fn accept(listener: &TcpListener, key: secp256k1::Keypair) -> Pool {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, writer) = accept_as_pool(stream, Responder::new(key, 3600))
            .await
            .unwrap();
        Pool { reader, writer }
    }

    use stratum_core::noise_sv2::Responder;

    /// Complete setup and open the extended channel; returns the open request.
    async fn handshake_and_open(pool: &mut Pool) {
        match pool.recv().await {
            AnyMessageOwned::Common(CommonMessagesOwned::SetupConnection(s)) => {
                assert_eq!(s.protocol, Protocol::MiningProtocol);
                assert_eq!(s.flags & SETUP_FLAG_REQUIRES_VERSION_ROLLING, 0b100);
                assert_eq!(s.vendor.as_bytes(), b"Mujina");
            }
            other => panic!("expected SetupConnection, got {other:?}"),
        }
        pool.send(AnyMessage::Common(CommonMessages::SetupConnectionSuccess(
            SetupConnectionSuccess {
                used_version: 2,
                flags: 0,
            },
        )))
        .await;
        match pool.recv().await {
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(o)) => {
                assert_eq!(o.user_identity.as_bytes(), b"worker.1");
                assert!(o.min_extranonce_size >= 4);
            }
            other => panic!("expected OpenExtendedMiningChannel, got {other:?}"),
        }
        let target = target_bytes(4);
        pool.send(AnyMessage::Mining(
            Mining::OpenExtendedMiningChannelSuccess(OpenExtendedMiningChannelSuccess {
                request_id: 1,
                channel_id: CHANNEL,
                target: U256::from(&target),
                extranonce_size: 8,
                extranonce_prefix: (&[0xaa, 0xbb, 0xcc, 0xdd]).try_into().unwrap(),
                group_channel_id: 1,
            }),
        ))
        .await;
    }

    async fn send_job(pool: &mut Pool, job_id: u32, ntime: Option<u32>) {
        let (prefix, suffix) = coinbase_parts();
        let path: Vec<U256> = Vec::new();
        let msg = NewExtendedMiningJob {
            channel_id: CHANNEL,
            job_id,
            ntime_start: Sv2Option::new(ntime),
            version: 0x2000_0000,
            version_rolling_allowed: true,
            merkle_path: Seq0255::try_from(path).unwrap(),
            coinbase_tx_prefix: B064K::try_from(prefix.as_slice()).unwrap(),
            coinbase_tx_suffix: B064K::try_from(suffix.as_slice()).unwrap(),
        };
        pool.send(AnyMessage::Mining(Mining::NewExtendedMiningJob(msg)))
            .await;
    }

    async fn send_prev_hash(pool: &mut Pool, job_id: u32, ntime: u32) {
        let prev = [0x11u8; 32];
        pool.send(AnyMessage::Mining(Mining::SetNewPrevHash(SetNewPrevHash {
            channel_id: CHANNEL,
            job_id,
            prev_hash: U256::from(&prev),
            ntime_start: ntime,
            nbits: 0x1703_4567,
        })))
        .await;
    }

    async fn next_event(rx: &mut mpsc::Receiver<SourceEvent>) -> SourceEvent {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for source event")
            .expect("event channel closed")
    }

    #[test]
    fn set_target_u256_is_little_endian() {
        // 0xff at byte 28 means the value 0xff << (8*28).
        let bytes = target_bytes(3);
        let target = u256_to_target(&U256::from(&bytes)).unwrap();
        assert_eq!(target.to_le_bytes(), bytes);
        // Pools send Target::MAX as the easiest target in channel setup.
        let easiest = Target::MAX.to_le_bytes();
        assert_eq!(u256_to_target(&U256::from(&easiest)).unwrap(), Target::MAX);
    }

    #[test]
    fn liveness_deadline_runs_from_the_last_frame_and_the_last_work() {
        let t0 = Instant::now();
        // Before any work only the read-idle limit applies, timed from the
        // last frame received (shares we send never move it).
        let (at, _, limit) = liveness_deadline(t0, None);
        assert_eq!((at, limit), (t0 + READ_IDLE_TIMEOUT, READ_IDLE_TIMEOUT));

        // Work at t0, frames still arriving later (for example share
        // rejections): the work gap fires first.
        let later = t0 + Duration::from_secs(200);
        let (at, why, limit) = liveness_deadline(later, Some(t0));
        assert_eq!((at, limit), (t0 + MAX_WORK_GAP, MAX_WORK_GAP));
        assert!(why.contains("accepted share"));

        // Work newer than the idle limit minus the work gap (here 400 s
        // after the last frame): the read-idle limit is nearer and applies.
        let fresh = t0 + Duration::from_secs(400);
        let (at, _, limit) = liveness_deadline(t0, Some(fresh));
        assert_eq!(limit, READ_IDLE_TIMEOUT);
        assert_eq!(at, t0 + READ_IDLE_TIMEOUT);
        assert!(MAX_WORK_GAP < READ_IDLE_TIMEOUT);
    }

    #[test]
    fn share_error_codes_are_classified() {
        assert_eq!(classify_sv2_share_error("stale-share"), ShareResult::Stale);
        assert_eq!(
            classify_sv2_share_error("invalid-job-id"),
            ShareResult::Stale
        );
        assert_eq!(
            classify_sv2_share_error("difficulty-too-low"),
            ShareResult::Rejected
        );
    }

    #[tokio::test]
    async fn future_job_activates_on_new_prev_hash_and_shares_are_tracked() {
        let (kp, auth) = keypair(9);
        let (_addr, cmd_tx, mut events, shutdown, listener) = start_source(kp, Some(auth)).await;
        let mut pool = accept(&listener, kp).await;
        handshake_and_open(&mut pool).await;

        // Future job, then the prev hash that activates it.
        send_job(&mut pool, 42, None).await;
        send_prev_hash(&mut pool, 42, 1_700_000_000).await;
        match next_event(&mut events).await {
            SourceEvent::ReplaceJob(t) => {
                assert_eq!(t.id, "42");
                assert_eq!(t.time, 1_700_000_000);
                assert_eq!(t.prev_blockhash.to_byte_array(), [0x11; 32]);
                match &t.merkle_root {
                    MerkleRootKind::Computed(m) => {
                        assert_eq!(m.extranonce_prefix, vec![0xaa, 0xbb, 0xcc, 0xdd]);
                        assert_eq!(m.extranonce_range.start().width(), 8);
                    }
                    _ => panic!("expected computed merkle root"),
                }
            }
            other => panic!("expected ReplaceJob, got {other:?}"),
        }

        // Submit a share and check every field.
        let extranonce = crate::job_source::Extranonce::from_array([1, 2, 3, 4, 5, 6, 7, 8]);
        cmd_tx
            .send(SourceCommand::SubmitShare(Share {
                job_id: "42".into(),
                nonce: 0xdead_beef,
                time: 1_700_000_001,
                version: Version::from_consensus(0x2000_0001),
                extranonce: Some(extranonce),
            }))
            .await
            .unwrap();
        let seq = match pool.recv().await {
            AnyMessageOwned::Mining(MiningOwned::SubmitSharesExtended(s)) => {
                assert_eq!(s.channel_id, CHANNEL);
                assert_eq!(s.job_id, 42);
                assert_eq!(s.nonce, 0xdead_beef);
                assert_eq!(s.ntime, 1_700_000_001);
                assert_eq!(s.version, 0x2000_0001);
                assert_eq!(s.extranonce.as_bytes(), &[1, 2, 3, 4, 5, 6, 7, 8]);
                s.sequence_number
            }
            other => panic!("expected SubmitSharesExtended, got {other:?}"),
        };

        // A second share, then one batched success for both.
        for _ in 0..1 {
            cmd_tx
                .send(SourceCommand::SubmitShare(Share {
                    job_id: "42".into(),
                    nonce: 1,
                    time: 1_700_000_002,
                    version: Version::from_consensus(0x2000_0000),
                    extranonce: None,
                }))
                .await
                .unwrap();
        }
        let seq2 = match pool.recv().await {
            AnyMessageOwned::Mining(MiningOwned::SubmitSharesExtended(s)) => s.sequence_number,
            other => panic!("expected SubmitSharesExtended, got {other:?}"),
        };
        assert_eq!(seq2, seq + 1);
        pool.send(AnyMessage::Mining(Mining::SubmitSharesSuccess(
            SubmitSharesSuccess {
                channel_id: CHANNEL,
                last_sequence_number: seq2,
                new_submits_accepted_count: 2,
                new_shares_sum: 2,
            },
        )))
        .await;
        assert!(matches!(
            next_event(&mut events).await,
            SourceEvent::ShareResult(ShareResult::Accepted)
        ));
        assert!(matches!(
            next_event(&mut events).await,
            SourceEvent::ShareResult(ShareResult::Accepted)
        ));

        // A third share rejected as stale.
        cmd_tx
            .send(SourceCommand::SubmitShare(Share {
                job_id: "42".into(),
                nonce: 2,
                time: 1_700_000_003,
                version: Version::from_consensus(0x2000_0000),
                extranonce: None,
            }))
            .await
            .unwrap();
        let seq3 = match pool.recv().await {
            AnyMessageOwned::Mining(MiningOwned::SubmitSharesExtended(s)) => s.sequence_number,
            other => panic!("expected SubmitSharesExtended, got {other:?}"),
        };
        let code = "stale-share";
        pool.send(AnyMessage::Mining(Mining::SubmitSharesError(
            SubmitSharesError {
                channel_id: CHANNEL,
                sequence_number: seq3,
                error_code: Str0255::try_from(code).unwrap(),
            },
        )))
        .await;
        assert!(matches!(
            next_event(&mut events).await,
            SourceEvent::ShareResult(ShareResult::Stale)
        ));

        // SetTarget updates the current job.
        let new_target = target_bytes(6);
        pool.send(AnyMessage::Mining(Mining::SetTarget(SetTarget {
            channel_id: CHANNEL,
            target: U256::from(&new_target),
        })))
        .await;
        match next_event(&mut events).await {
            SourceEvent::UpdateJob(t) => {
                assert_eq!(t.share_target.to_le_bytes(), new_target);
            }
            other => panic!("expected UpdateJob, got {other:?}"),
        }

        // SetExtranoncePrefix updates the prefix of the current job.
        pool.send(AnyMessage::Mining(Mining::SetExtranoncePrefix(
            SetExtranoncePrefix {
                channel_id: CHANNEL,
                extranonce_prefix: (&[1u8, 2, 3, 4][..]).try_into().unwrap(),
            },
        )))
        .await;
        match next_event(&mut events).await {
            SourceEvent::UpdateJob(t) => match &t.merkle_root {
                MerkleRootKind::Computed(m) => assert_eq!(m.extranonce_prefix, vec![1, 2, 3, 4]),
                _ => panic!("expected computed merkle root"),
            },
            other => panic!("expected UpdateJob, got {other:?}"),
        }

        // CloseChannel drops the connection; jobs are cleared and the source reconnects.
        let reason = "going away";
        pool.send(AnyMessage::Mining(Mining::CloseChannel(CloseChannel {
            channel_id: CHANNEL,
            reason_code: Str0255::try_from(reason).unwrap(),
        })))
        .await;
        assert!(matches!(
            next_event(&mut events).await,
            SourceEvent::ClearJobs
        ));
        let _pool2 = tokio::time::timeout(Duration::from_secs(5), accept(&listener, kp))
            .await
            .expect("source did not reconnect");
        shutdown.cancel();
    }

    #[tokio::test]
    async fn wrong_authority_key_is_rejected() {
        let (kp, _) = keypair(9);
        let (_, other_auth) = keypair(10);
        let (_addr, _cmd, mut events, shutdown, listener) =
            start_source(kp, Some(other_auth)).await;
        let (stream, _) = listener.accept().await.unwrap();
        // The pool side may fail or the client may drop; either way no job arrives.
        let _ = accept_as_pool(stream, Responder::new(kp, 3600)).await;
        let got = tokio::time::timeout(Duration::from_millis(1500), events.recv()).await;
        assert!(
            !matches!(
                got,
                Ok(Some(SourceEvent::ReplaceJob(_) | SourceEvent::UpdateJob(_)))
            ),
            "handshake with the wrong key must not produce jobs"
        );
        shutdown.cancel();
    }
}

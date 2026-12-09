use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::{
    sync::{mpsc, oneshot, Notify},
    task::JoinSet,
};

use crate::{commands::Signal, config::Config, retry::Retry, rpc::RpcRequest};

pub const MAX_SAMPLES: usize = 64;
pub const MAX_BATCH_BYTES: usize = 2 * 1024 * 1024 - 1024;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LatencyProtocol {
    Tcp,
    Icmp,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct DirectLatencyTarget {
    pub id: String,
    #[serde(deserialize_with = "deserialize_target_version")]
    pub target_version: String,
    pub protocol: LatencyProtocol,
    pub host: String,
    pub port: Option<u16>,
    pub target: String,
    pub interval_seconds: u64,
    pub timeout_ms: u64,
}

fn deserialize_target_version<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let version = String::deserialize(deserializer)?;
    if version.len() != 16 || !version.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(serde::de::Error::custom(
            "target_version must be 16 lowercase hexadecimal characters",
        ));
    }
    Ok(version)
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct DirectMonitorProbeTarget {
    pub monitor_id: String,
    pub source_version: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub target: String,
    pub method: String,
    pub options: serde_json::Map<String, Value>,
    pub expected_status: String,
    pub keyword: Option<String>,
    pub interval_sec: u64,
    pub timeout_ms: u64,
    pub check_ssl: i32,
    pub check_domain: i32,
    pub check_dns: i32,
    pub warn_days: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct DirectLatencySample {
    pub target_id: String,
    pub target_version: String,
    pub observed_at: u64,
    pub success: bool,
    pub latency_ms: Option<f64>,
    pub error: Option<String>,
}

impl DirectLatencySample {
    pub(crate) fn measured(
        target_id: String,
        target_version: String,
        observed_at: u64,
        result: Result<f64>,
    ) -> Self {
        let result = result.and_then(|latency| {
            ensure!(
                latency.is_finite() && latency >= 0.0,
                "invalid measured latency"
            );
            Ok(latency)
        });
        match result {
            Ok(latency) => Self {
                target_id,
                target_version,
                observed_at,
                success: true,
                latency_ms: Some(latency),
                error: None,
            },
            Err(error) => {
                let message: String = error.to_string().chars().take(512).collect();
                Self {
                    target_id,
                    target_version,
                    observed_at,
                    success: false,
                    latency_ms: None,
                    error: (!message.trim().is_empty()).then_some(message),
                }
            }
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct DirectMonitorProbeSample {
    pub monitor_id: String,
    pub source_version: String,
    pub scheduled_at: u64,
    pub observed_at: u64,
    pub status: u8,
    pub latency_ms: u64,
    pub status_code: u16,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub days_left: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub addons: Option<Value>,
}

pub(crate) fn utf8_text(text: &str, limit: usize) -> String {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Default, Deserialize)]
pub(crate) struct TargetUpdate {
    pub latency_targets_version: Option<String>,
    pub latency_targets_unchanged: Option<bool>,
    pub latency_targets: Option<Vec<DirectLatencyTarget>>,
    pub monitor_targets_version: Option<String>,
    pub monitor_targets_unchanged: Option<bool>,
    pub monitor_targets: Option<Vec<DirectMonitorProbeTarget>>,
}

#[derive(Clone, Default)]
pub(crate) struct Targets {
    pub latency_targets_version: Option<String>,
    pub monitor_targets_version: Option<String>,
    pub latency: Vec<DirectLatencyTarget>,
    pub monitors: Vec<DirectMonitorProbeTarget>,
    latency_supported: bool,
    monitor_supported: bool,
    latency_epoch: u64,
    monitor_epoch: u64,
    latency_generations: HashMap<String, u64>,
    monitor_generations: HashMap<String, u64>,
    pub(crate) execution_epoch: u64,
}

impl Targets {
    pub fn apply(&mut self, update: TargetUpdate) -> Result<bool> {
        if update.latency_targets_unchanged != Some(true) {
            if let Some(targets) = &update.latency_targets {
                ensure!(
                    targets
                        .iter()
                        .all(|t| t.interval_seconds > 0 && t.timeout_ms > 0),
                    "invalid latency target schedule"
                );
            }
        }
        if update.monitor_targets_unchanged != Some(true) {
            if let Some(targets) = &update.monitor_targets {
                ensure!(
                    targets.iter().all(|t| t.interval_sec > 0
                        && t.timeout_ms > 0
                        && t.timeout_ms <= 3_600_000),
                    "invalid monitor target schedule"
                );
            }
        }
        let mut changed = self.latency_supported != update.latency_targets_version.is_some()
            || self.monitor_supported != update.monitor_targets_version.is_some();
        if self.latency_supported && update.latency_targets_version.is_none() {
            self.latency_epoch += 1;
            self.latency.clear();
            self.latency_generations.clear();
            self.latency_targets_version = None;
        }
        if self.monitor_supported && update.monitor_targets_version.is_none() {
            self.monitor_epoch += 1;
            self.monitors.clear();
            self.monitor_generations.clear();
            self.monitor_targets_version = None;
        }
        self.latency_supported = update.latency_targets_version.is_some();
        self.monitor_supported = update.monitor_targets_version.is_some();
        if update.latency_targets_unchanged != Some(true) {
            if let Some(targets) = update.latency_targets {
                changed |= self.latency != targets
                    || self.latency_targets_version != update.latency_targets_version;
                if self.latency != targets || self.latency_targets_version != update.latency_targets_version {
                    self.latency_epoch += 1;
                }
                self.latency_generations.retain(|id, _| targets.iter().any(|t| &t.id == id));
                for target in &targets {
                    if !self.latency.contains(target) {
                        self.latency_generations.insert(target.id.clone(), self.latency_epoch);
                    }
                }
                self.latency = targets;
                self.latency_targets_version = update.latency_targets_version;
            }
        }
        if update.monitor_targets_unchanged != Some(true) {
            if let Some(targets) = update.monitor_targets {
                changed |= self.monitors != targets
                    || self.monitor_targets_version != update.monitor_targets_version;
                if self.monitors != targets || self.monitor_targets_version != update.monitor_targets_version {
                    self.monitor_epoch += 1;
                }
                self.monitor_generations.retain(|id, _| targets.iter().any(|t| &t.monitor_id == id));
                for target in &targets {
                    if !self.monitors.contains(target) {
                        self.monitor_generations.insert(target.monitor_id.clone(), self.monitor_epoch);
                    }
                }
                self.monitors = targets;
                self.monitor_targets_version = update.monitor_targets_version;
            }
        }
        Ok(changed)
    }

    pub fn poll_jobs(&self, cfg: &Config) -> bool {
        cfg.allow_commands || (cfg.allow_probes && !self.direct_supported())
    }

    pub fn direct_supported(&self) -> bool {
        self.latency_supported || self.monitor_supported
    }

    pub(crate) fn epoch(&self, kind: Kind) -> u64 {
        match kind {
            Kind::Latency => self.latency_epoch,
            Kind::Monitor => self.monitor_epoch,
        }
    }

    fn generation(&self, kind: Kind, id: &str) -> Option<u64> {
        match kind {
            Kind::Latency => self.latency_generations.get(id),
            Kind::Monitor => self.monitor_generations.get(id),
        }.copied()
    }

    fn sample_current(&self, sample: &PendingSample) -> bool {
        self.supports(sample.kind)
            && sample.expires_at >= now()
            && self.generation(sample.kind, sample.id()) == Some(sample.epoch)
    }

    fn supports(&self, kind: Kind) -> bool {
        match kind {
            Kind::Latency => self.latency_supported,
            Kind::Monitor => self.monitor_supported,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Shared {
    pub targets: Arc<Mutex<Targets>>,
    pub resync: Arc<Notify>,
}

impl Shared {
    pub fn snapshot(&self) -> Targets {
        self.targets.lock().unwrap().clone()
    }

    pub fn invalidate_latency(&self, expected_epoch: u64) -> bool {
        let mut targets = self.targets.lock().unwrap();
        if targets.latency_epoch != expected_epoch {
            return false;
        }
        targets.latency_targets_version = None;
        targets.latency.clear();
        targets.latency_generations.clear();
        targets.latency_epoch += 1;
        self.resync.notify_one();
        true
    }

    pub fn invalidate_monitors(&self, expected_epoch: u64) -> bool {
        let mut targets = self.targets.lock().unwrap();
        if targets.monitor_epoch != expected_epoch { return false; }
        targets.monitor_targets_version = None;
        targets.monitors.clear();
        targets.monitor_generations.clear();
        targets.monitor_epoch += 1;
        self.resync.notify_one();
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Latency,
    Monitor,
}

impl Kind {
    pub fn method(self) -> &'static str {
        match self {
            Self::Latency => "latency_results",
            Self::Monitor => "probe_results",
        }
    }
    pub fn path(self) -> &'static str {
        match self {
            Self::Latency => "/latency-results/",
            Self::Monitor => "/probe-results/",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Batch {
    pub kind: Kind,
    pub samples: Vec<Value>,
}

impl Batch {
    pub fn new(kind: Kind, samples: Vec<Value>) -> Result<Self> {
        ensure!(
            (1..=MAX_SAMPLES).contains(&samples.len()),
            "direct batch must contain 1..=64 samples"
        );
        let batch = Self { kind, samples };
        ensure!(serde_json::to_vec(&batch.frame())?.len() <= MAX_BATCH_BYTES, "direct batch exceeds byte limit");
        Ok(batch)
    }
    pub fn params(&self) -> Value {
        json!({"samples": self.samples})
    }
    pub fn frame(&self) -> RpcRequest {
        RpcRequest::notification(self.kind.method(), self.params())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("monitor_target_stale")]
pub struct MonitorTargetStale;

#[derive(Debug, thiserror::Error)]
#[error("latency_target_stale")]
pub struct LatencyTargetStale;

pub fn stale_http(kind: Kind, status: u16, body: &[u8]) -> bool {
    let code = match kind {
        Kind::Latency => "latency_target_stale",
        Kind::Monitor => "monitor_target_stale",
    };
    status == 409
        && serde_json::from_slice::<Value>(body).is_ok_and(|v| v["error"] == code)
}

pub fn validate_ack(value: &Value, count: usize) -> Result<()> {
    #[derive(Deserialize)]
    struct Ack {
        ok: bool,
        accepted: usize,
        duplicate: usize,
        rejected: usize,
    }
    let ack: Ack = serde_json::from_value(value.clone())?;
    ensure!(
        ack.ok && ack.rejected == 0 && ack.accepted.checked_add(ack.duplicate) == Some(count),
        "direct samples were not acknowledged"
    );
    Ok(())
}

pub struct Report {
    batch: Batch,
    samples: Vec<PendingSample>,
    shared: Shared,
    receipt: oneshot::Sender<Result<()>>,
}

impl Report {
    pub fn batch(&self, allow_probes: bool) -> Option<&Batch> {
        let targets = self.shared.snapshot();
        (allow_probes
            && self.samples.iter().all(|sample| targets.sample_current(sample)))
            .then_some(&self.batch)
    }
    pub fn complete(self, result: Result<()>) {
        let _ = self.receipt.send(result);
    }
}

#[derive(Clone)]
struct PendingSample {
    kind: Kind,
    value: Value,
    epoch: u64,
    expires_at: u64,
}

impl PendingSample {
    fn id(&self) -> &str {
        let field = if self.kind == Kind::Latency { "target_id" } else { "monitor_id" };
        self.value[field].as_str().unwrap_or("")
    }
}

#[derive(Default)]
struct Schedule {
    latency: HashMap<String, (DirectLatencyTarget, u64, u64)>,
    monitors: HashMap<String, (DirectMonitorProbeTarget, u64, u64)>,
}

pub fn monitor_slot(now: u64, interval: u64) -> u64 {
    now - now % interval
}

impl Schedule {
    fn due(
        &mut self,
        targets: &Targets,
        now: u64,
        running: &HashSet<String>,
        limit: usize,
    ) -> Vec<Work> {
        self.latency
            .retain(|id, _| targets.latency.iter().any(|t| &t.id == id));
        self.monitors
            .retain(|id, _| targets.monitors.iter().any(|t| &t.monitor_id == id));
        let mut due = Vec::new();
        for target in targets.latency.iter().filter(|_| targets.latency_supported) {
            if running.contains(&format!("latency:{}", target.id)) {
                continue;
            }
            if self.latency.get(&target.id).is_some_and(|(old, at, generation)| {
                old == target && Some(*generation) == targets.generation(Kind::Latency, &target.id) && now < at.saturating_add(target.interval_seconds)
            }) {
                continue;
            }
            let last = self.latency.get(&target.id).map_or(0, |(_, at, _)| *at);
            due.push((last, Work::Latency(target.clone(), targets.generation(Kind::Latency, &target.id).unwrap_or(0))));
        }
        for target in targets
            .monitors
            .iter()
            .filter(|_| targets.monitor_supported)
        {
            if running.contains(&format!("monitor:{}", target.monitor_id)) {
                continue;
            }
            let slot = monitor_slot(now, target.interval_sec);
            if self
                .monitors
                .get(&target.monitor_id)
                .is_some_and(|(old, at, generation)| old == target && Some(*generation) == targets.generation(Kind::Monitor, &target.monitor_id) && *at >= slot)
            {
                continue;
            }
            // Only launch within the receiver's observation window for this slot.
            if now > slot + 120 {
                continue;
            }
            let last = self
                .monitors
                .get(&target.monitor_id)
                .map_or(0, |(_, at, _)| *at);
            due.push((
                last,
                Work::Monitor(target.clone(), slot, targets.generation(Kind::Monitor, &target.monitor_id).unwrap_or(0)),
            ));
        }
        due.sort_by_key(|(last, _)| *last);
        let work: Vec<_> = due.into_iter().take(limit).map(|(_, work)| work).collect();
        for item in &work {
            match item {
                Work::Latency(target, generation) => {
                    self.latency
                        .insert(target.id.clone(), (target.clone(), now, *generation));
                }
                Work::Monitor(target, slot, generation) => {
                    self.monitors
                        .insert(target.monitor_id.clone(), (target.clone(), *slot, *generation));
                }
            }
        }
        work
    }
}

#[derive(Clone)]
enum Work {
    Latency(DirectLatencyTarget, u64),
    Monitor(DirectMonitorProbeTarget, u64, u64),
}

impl Work {
    fn key(&self) -> String {
        match self {
            Self::Latency(t, _) => format!("latency:{}", t.id),
            Self::Monitor(t, ..) => format!("monitor:{}", t.monitor_id),
        }
    }
    fn current(&self, targets: &Targets) -> bool {
        match self {
            Self::Latency(t, epoch) => targets.supports(Kind::Latency) && targets.generation(Kind::Latency, &t.id) == Some(*epoch),
            Self::Monitor(t, _, epoch) => targets.supports(Kind::Monitor) && targets.generation(Kind::Monitor, &t.monitor_id) == Some(*epoch),
        }
    }

    async fn execute(self, client: &reqwest::Client) -> Result<PendingSample> {
        Ok(match self {
            Self::Latency(target, epoch) => {
                let sample = crate::probes::execute_latency(client, target).await;
                PendingSample {
                    kind: Kind::Latency,
                    epoch,
                    expires_at: sample.observed_at + 600,
                    value: serde_json::to_value(sample)?,
                }
            }
            Self::Monitor(target, slot, epoch) => {
                let window = target.timeout_ms.div_ceil(1000) + 120;
                let last_slot_acceptance = slot + target.interval_sec + window;
                let sample = crate::probes::execute_monitor(client, target, slot).await?;
                let expires_at = last_slot_acceptance.min(sample.observed_at + window);
                PendingSample {
                    kind: Kind::Monitor,
                    epoch,
                    expires_at,
                    value: serde_json::to_value(sample)?,
                }
            }
        })
    }
}

pub(crate) async fn run(
    cfg: &Config,
    client: reqwest::Client,
    shared: Shared,
    signals: mpsc::Sender<Signal>,
) {
    if !cfg.allow_probes {
        return;
    }
    let (latency_tx, latency_rx) = mpsc::channel(128);
    let (monitor_tx, monitor_rx) = mpsc::channel(128);
    tokio::join!(
        schedule(client, shared.clone(), [latency_tx, monitor_tx]),
        upload(shared.clone(), signals.clone(), latency_rx),
        upload(shared, signals, monitor_rx)
    );
}

async fn schedule(client: reqwest::Client, shared: Shared, tx: [mpsc::Sender<PendingSample>; 2]) {
    let mut ticker = tokio::time::interval(Duration::from_millis(250));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut schedule = Schedule::default();
    let mut tasks = JoinSet::new();
    let mut running = HashSet::new();
    let mut active = HashMap::<String, (Work, tokio::task::AbortHandle, u64)>::new();
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let targets = shared.snapshot();
                active.retain(|key, (work, handle, epoch)| {
                    if work.current(&targets) && *epoch == targets.execution_epoch { return true; }
                    handle.abort();
                    match work {
                        Work::Latency(target, _) => { schedule.latency.remove(&target.id); }
                        Work::Monitor(target, ..) => { schedule.monitors.remove(&target.monitor_id); }
                    }
                    running.remove(key);
                    false
                });
                for work in schedule.due(&targets, now(), &running, 16usize.saturating_sub(tasks.len())) {
                    let client = client.clone();
                    let key = work.key();
                    running.insert(key.clone());
                    let executing = work.clone();
                    let task_key = key.clone();
                    let handle = tasks.spawn(async move { (task_key, executing.execute(&client).await) });
                    active.insert(key, (work, handle, targets.execution_epoch));
                }
            }
            Some(result) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                match result {
                    Ok((id, (key, result))) => {
                        if active.get(&key).is_none_or(|(_, handle, _)| handle.id() != id) { continue; }
                        running.remove(&key);
                        active.remove(&key);
                        match result {
                            Ok(sample) => {
                                let index = usize::from(sample.kind == Kind::Monitor);
                                if let Err(error) = tx[index].try_send(sample) { tracing::warn!(%error, "direct sample queue unavailable; sample discarded"); }
                            },
                            Err(error) => tracing::warn!(%error, "direct probe execution failed"),
                        }
                    }
                    Err(error) if error.is_cancelled() => {},
                    Err(error) => {
                        tracing::error!(%error, "direct probe task failed");
                        tasks.abort_all();
                        while tasks.join_next().await.is_some() {}
                        running.clear();
                        active.clear();
                    }
                }
            }
        }
    }
}

async fn upload(
    shared: Shared,
    signals: mpsc::Sender<Signal>,
    mut rx: mpsc::Receiver<PendingSample>,
) {
    while let Some(first) = rx.recv().await {
        let mut pending = vec![first];
        while pending.len() < 128 {
            match rx.try_recv() {
                Ok(sample) => pending.push(sample),
                Err(_) => break,
            }
        }
        for kind in [Kind::Latency, Kind::Monitor] {
            let samples: Vec<_> = pending
                .iter()
                .filter(|sample| sample.kind == kind)
                .cloned()
                .collect();
            for chunk in sample_chunks(samples) {
                let mut retry = Retry::new(Duration::from_secs(5), Duration::from_secs(60));
                loop {
                    let current = shared.snapshot();
                    let live: Vec<_> = chunk
                        .iter()
                        .filter(|sample| {
                            current.sample_current(sample)
                        })
                        .collect();
                    if live.is_empty() {
                        break;
                    }
                    let batch =
                        Batch::new(kind, live.iter().map(|s| s.value.clone()).collect()).unwrap();
                    let (receipt, completion) = oneshot::channel();
                    let report = Report {
                        batch,
                        samples: live.iter().map(|s| (*s).clone()).collect(),
                        shared: shared.clone(),
                        receipt,
                    };
                    if signals.send(Signal::DirectReport(report)).await.is_err() {
                        return;
                    }
                    let result = completion
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("direct report interrupted")));
                    match result {
                        Ok(()) => break,
                        Err(error) if error.is::<MonitorTargetStale>() => {
                            shared.invalidate_monitors(current.epoch(kind));
                            break;
                        }
                        Err(error) if error.is::<LatencyTargetStale>() => {
                            shared.invalidate_latency(current.epoch(kind));
                            break;
                        }
                        Err(error) => {
                            tokio::time::sleep(retry.fail(&error, "direct results")).await;
                        }
                    }
                }
            }
        }
    }
}

fn sample_chunks(samples: Vec<PendingSample>) -> Vec<Vec<PendingSample>> {
    let mut chunks = Vec::new();
    let mut chunk = Vec::new();
    let mut bytes = 1024; // reserve the RPC envelope and assigned ID
    for sample in samples {
        let size = serde_json::to_vec(&sample.value).expect("JSON value").len() + 1;
        if size + 1024 > MAX_BATCH_BYTES {
            tracing::warn!(target = sample.id(), size, "direct sample exceeds byte limit; discarded");
            continue;
        }
        if chunk.len() == MAX_SAMPLES || bytes + size > MAX_BATCH_BYTES {
            chunks.push(std::mem::take(&mut chunk));
            bytes = 1024;
        }
        bytes += size;
        chunk.push(sample);
    }
    if !chunk.is_empty() { chunks.push(chunk); }
    chunks
}

#[cfg(test)]
pub(crate) mod tests;

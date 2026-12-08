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

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LatencyProtocol {
    Tcp,
    Icmp,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct DirectLatencyTarget {
    pub id: String,
    pub protocol: LatencyProtocol,
    pub host: String,
    pub port: Option<u16>,
    pub target: String,
    pub interval_seconds: u64,
    pub timeout_ms: u64,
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
    pub observed_at: u64,
    pub success: bool,
    pub latency_ms: Option<f64>,
    pub error: Option<String>,
}

impl DirectLatencySample {
    pub(crate) fn measured(target_id: String, observed_at: u64, result: Result<f64>) -> Self {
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
                observed_at,
                success: true,
                latency_ms: Some(latency),
                error: None,
            },
            Err(error) => {
                let message: String = error.to_string().chars().take(512).collect();
                Self {
                    target_id,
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
        self.latency_supported = update.latency_targets_version.is_some();
        self.monitor_supported = update.monitor_targets_version.is_some();
        let mut changed = false;
        if update.latency_targets_unchanged != Some(true) {
            if let Some(targets) = update.latency_targets {
                changed |= self.latency != targets
                    || self.latency_targets_version != update.latency_targets_version;
                if self.latency != targets {
                    self.latency_epoch += 1;
                }
                self.latency = targets;
                self.latency_targets_version = update.latency_targets_version;
            }
        }
        if update.monitor_targets_unchanged != Some(true) {
            if let Some(targets) = update.monitor_targets {
                changed |= self.monitors != targets
                    || self.monitor_targets_version != update.monitor_targets_version;
                if self.monitors != targets {
                    self.monitor_epoch += 1;
                }
                self.monitors = targets;
                self.monitor_targets_version = update.monitor_targets_version;
            }
        }
        Ok(changed)
    }

    pub fn poll_jobs(&self, cfg: &Config) -> bool {
        if !cfg.allow_probes {
            return false;
        }
        // Commands still arrive through /jobs; no separate command-pull endpoint.
        !(self.latency_supported || self.monitor_supported) || cfg.allow_commands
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

    pub fn invalidate_monitors(&self) {
        let mut targets = self.targets.lock().unwrap();
        targets.monitor_targets_version = None;
        targets.monitors.clear();
        targets.monitor_epoch += 1;
        self.resync.notify_one();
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
        Ok(Self { kind, samples })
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

pub fn stale_http(kind: Kind, status: u16, body: &[u8]) -> bool {
    kind == Kind::Monitor
        && status == 409
        && serde_json::from_slice::<Value>(body).is_ok_and(|v| v["error"] == "monitor_target_stale")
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
    epoch: u64,
    expires_at: u64,
    shared: Shared,
    receipt: oneshot::Sender<Result<()>>,
}

impl Report {
    pub fn batch(&self, allow_probes: bool) -> Option<&Batch> {
        let targets = self.shared.snapshot();
        (allow_probes
            && now() <= self.expires_at
            && targets.supports(self.batch.kind)
            && targets.epoch(self.batch.kind) == self.epoch)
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

#[derive(Default)]
struct Schedule {
    latency: HashMap<String, (DirectLatencyTarget, u64)>,
    monitors: HashMap<String, (DirectMonitorProbeTarget, u64)>,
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
            if self.latency.get(&target.id).is_some_and(|(old, at)| {
                old == target && now < at.saturating_add(target.interval_seconds)
            }) {
                continue;
            }
            let last = self.latency.get(&target.id).map_or(0, |(_, at)| *at);
            due.push((last, Work::Latency(target.clone(), targets.latency_epoch)));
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
                .is_some_and(|(old, at)| old == target && *at >= slot)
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
                .map_or(0, |(_, at)| *at);
            due.push((
                last,
                Work::Monitor(target.clone(), slot, targets.monitor_epoch),
            ));
        }
        due.sort_by_key(|(last, _)| *last);
        let work: Vec<_> = due.into_iter().take(limit).map(|(_, work)| work).collect();
        for item in &work {
            match item {
                Work::Latency(target, _) => {
                    self.latency
                        .insert(target.id.clone(), (target.clone(), now));
                }
                Work::Monitor(target, slot, _) => {
                    self.monitors
                        .insert(target.monitor_id.clone(), (target.clone(), *slot));
                }
            }
        }
        work
    }
}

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
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                for work in schedule.due(&shared.snapshot(), now(), &running, 16 - tasks.len()) {
                    let client = client.clone();
                    let key = work.key();
                    running.insert(key.clone());
                    tasks.spawn(async move { (key, work.execute(&client).await) });
                }
            }
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                match result {
                    Ok((key, result)) => {
                        running.remove(&key);
                        match result {
                            Ok(sample) => {
                                let index = usize::from(sample.kind == Kind::Monitor);
                                if let Err(error) = tx[index].try_send(sample) { tracing::warn!(%error, "direct sample queue unavailable; sample discarded"); }
                            },
                            Err(error) => tracing::warn!(%error, "direct probe execution failed"),
                        }
                    }
                    Err(error) => {
                        tracing::error!(%error, "direct probe task failed");
                        tasks.abort_all();
                        while tasks.join_next().await.is_some() {}
                        running.clear();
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
            for chunk in samples.chunks(MAX_SAMPLES) {
                let mut retry = Retry::new(Duration::from_secs(5), Duration::from_secs(60));
                loop {
                    let current = shared.snapshot();
                    let live: Vec<_> = chunk
                        .iter()
                        .filter(|sample| {
                            current.supports(kind)
                                && sample.expires_at >= now()
                                && sample.epoch == current.epoch(kind)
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
                        epoch: current.epoch(kind),
                        expires_at: live.iter().map(|s| s.expires_at).min().unwrap(),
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
                            shared.invalidate_monitors();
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

#[cfg(test)]
pub(crate) mod tests;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, atomic::{AtomicU8, Ordering}};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

use crate::{commands::Signal, config::Config, rpc::endpoint};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// 控制台可远程调整的运行参数，不包含连接凭据。
/// Runtime settings remotely adjustable from the console, excluding connection credentials.
pub struct RuntimeConfig {
    pub sample_interval_secs: u64,
    pub report_interval_secs: u64,
    pub include_nics: Vec<String>,
    pub exclude_nics: Vec<String>,
    pub include_mounts: Vec<String>,
    pub exclude_mounts: Vec<String>,
    pub auto_update: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collect_public_ip: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collect_geo: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collect_system_meta: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collect_interfaces: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collect_mounts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collect_processes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collect_gpus: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collect_sensors: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collect_containers: Option<bool>,
}

impl RuntimeConfig {
    pub fn current(cfg: &Config) -> Self {
        Self {
            sample_interval_secs: cfg.sample_interval_secs,
            report_interval_secs: cfg.report_interval_secs,
            include_nics: cfg.include_nics.clone(),
            exclude_nics: cfg.exclude_nics.clone(),
            include_mounts: cfg.include_mounts.clone(),
            exclude_mounts: cfg.exclude_mounts.clone(),
            auto_update: cfg.auto_update && auto_update_supported(cfg),
            collect_public_ip: Some(cfg.collect_public_ip),
            collect_geo: Some(cfg.collect_geo),
            collect_system_meta: Some(cfg.collect_system_meta),
            collect_interfaces: Some(cfg.collect_interfaces),
            collect_mounts: Some(cfg.collect_mounts),
            collect_processes: Some(cfg.collect_processes),
            collect_gpus: Some(cfg.collect_gpus),
            collect_sensors: Some(cfg.collect_sensors),
            collect_containers: Some(cfg.collect_containers),
        }
    }

    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.sample_interval_secs >= 1
                && self.sample_interval_secs <= self.report_interval_secs
                && self.report_interval_secs <= 1800,
            "invalid sample/report interval"
        );
        for values in [
            &self.include_nics,
            &self.exclude_nics,
            &self.include_mounts,
            &self.exclude_mounts,
        ] {
            anyhow::ensure!(
                values.len() <= 32
                    && values.iter().all(|value| !value.is_empty()
                        && value.chars().count() <= 256
                        && !value.chars().any(char::is_control)),
                "invalid interface/mount filter"
            );
        }
        Ok(())
    }

    fn prepare(&self, cfg: &Config, revision: &str) -> Result<(Config, Vec<u8>)> {
        self.validate()?;
        anyhow::ensure!(valid_revision(revision), "invalid configuration revision");
        let current = Self::current(cfg);
        // 显式 CLI 或环境变量配置优先，远程配置只能保持这些字段的当前值。
        // Explicit CLI or environment settings take priority; remote updates must preserve their values.
        let locks = &cfg.runtime_overrides;
        let conflicts = [
            (locks.collect_public_ip && self.collect_public_ip.is_some_and(|value| value != cfg.collect_public_ip), "collect_public_ip"),
            (locks.collect_geo && self.collect_geo.is_some_and(|value| value != cfg.collect_geo), "collect_geo"),
            (locks.collect_system_meta && self.collect_system_meta.is_some_and(|value| value != cfg.collect_system_meta), "collect_system_meta"),
            (locks.collect_interfaces && self.collect_interfaces.is_some_and(|value| value != cfg.collect_interfaces), "collect_interfaces"),
            (locks.collect_mounts && self.collect_mounts.is_some_and(|value| value != cfg.collect_mounts), "collect_mounts"),
            (locks.collect_processes && self.collect_processes.is_some_and(|value| value != cfg.collect_processes), "collect_processes"),
            (locks.collect_gpus && self.collect_gpus.is_some_and(|value| value != cfg.collect_gpus), "collect_gpus"),
            (locks.collect_sensors && self.collect_sensors.is_some_and(|value| value != cfg.collect_sensors), "collect_sensors"),
            (locks.collect_containers && self.collect_containers.is_some_and(|value| value != cfg.collect_containers), "collect_containers"),
            (locks.sample_interval && self.sample_interval_secs != current.sample_interval_secs, "sample_interval"),
            (locks.report_interval && self.report_interval_secs != current.report_interval_secs, "report_interval"),
            (locks.include_nics && !same_members(&self.include_nics, &current.include_nics), "include_nics"),
            (locks.exclude_nics && !same_members(&self.exclude_nics, &current.exclude_nics), "exclude_nics"),
            (locks.include_mounts && !same_members(&self.include_mounts, &current.include_mounts), "include_mounts"),
            (locks.exclude_mounts && !same_members(&self.exclude_mounts, &current.exclude_mounts), "exclude_mounts"),
            (locks.auto_update && self.auto_update != cfg.auto_update, "auto_update"),
        ];
        if let Some((_, name)) = conflicts.iter().find(|(conflict, _)| *conflict) {
            anyhow::bail!("{name} is controlled by CLI or environment");
        }
        anyhow::ensure!(!self.auto_update || auto_update_supported(cfg), "this installation cannot restart after an automatic update");
        let mut document: Value = match std::fs::read(&cfg.config_path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).context("cannot parse existing configuration")?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(error) => return Err(error).context("cannot read existing configuration"),
        };
        Config::validate_document(&document)?;
        let object = document
            .as_object_mut()
            .context("existing configuration is not an object")?;
        let mut updates = serde_json::to_value(self)?.as_object().unwrap().clone();
        updates.remove("sample_interval_secs");
        updates.remove("report_interval_secs");
        updates.insert("sample_interval".into(), json!(self.sample_interval_secs));
        updates.insert("report_interval".into(), json!(self.report_interval_secs));
        updates.insert("runtime_revision".into(), json!(revision));
        object.extend(updates);
        let document = serde_json::to_vec_pretty(&document)?;
        let mut next = cfg.clone();
        next.sample_interval_secs = self.sample_interval_secs;
        next.report_interval_secs = self.report_interval_secs;
        if !locks.include_nics { next.include_nics = self.include_nics.clone(); }
        if !locks.exclude_nics { next.exclude_nics = self.exclude_nics.clone(); }
        if !locks.include_mounts { next.include_mounts = self.include_mounts.clone(); }
        if !locks.exclude_mounts { next.exclude_mounts = self.exclude_mounts.clone(); }
        next.auto_update = self.auto_update;
        if let Some(value) = self.collect_public_ip { next.collect_public_ip = value; }
        if let Some(value) = self.collect_geo { next.collect_geo = value; }
        if let Some(value) = self.collect_system_meta { next.collect_system_meta = value; }
        if let Some(value) = self.collect_interfaces { next.collect_interfaces = value; }
        if let Some(value) = self.collect_mounts { next.collect_mounts = value; }
        if let Some(value) = self.collect_processes { next.collect_processes = value; }
        if let Some(value) = self.collect_gpus { next.collect_gpus = value; }
        if let Some(value) = self.collect_sensors { next.collect_sensors = value; }
        if let Some(value) = self.collect_containers { next.collect_containers = value; }

        Ok((next, document))
    }
}

fn same_members(left: &[String], right: &[String]) -> bool {
    use std::collections::BTreeSet;
    left.iter().collect::<BTreeSet<_>>() == right.iter().collect::<BTreeSet<_>>()
}

pub fn auto_update_supported(cfg: &Config) -> bool {
    if !crate::commands::is_supervised(cfg.service_tier.as_deref()) || crate::updater::is_container() { return false; }
    #[cfg(windows)]
    return crate::management::load(&cfg.config_path).is_ok_and(|installation| installation.manager == "windows-task");
    #[cfg(not(windows))]
    true
}

fn valid_revision(revision: &str) -> bool {
    revision.len() == 32
        && revision
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

const PENDING: u8 = 0;
const CLAIMED: u8 = 1;
const CANCELLED: u8 = 2;

type Completion = oneshot::Receiver<Result<(), String>>;

#[derive(Default)]
struct ClaimState(AtomicU8);

impl ClaimState {
    fn claim(&self) -> bool {
        self.0.compare_exchange(PENDING, CLAIMED, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }

    fn cancel(&self) -> bool {
        self.0.compare_exchange(PENDING, CANCELLED, Ordering::SeqCst, Ordering::SeqCst).is_ok()
    }
}

struct CancelOnDrop(Arc<ClaimState>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

// 超时只取消未认领的配置；采样器已认领时继续等待，避免误报写入结果。
// A timeout cancels only unclaimed updates; wait for a claimed update to avoid misreporting its commit.
async fn wait_for_claim(state: &ClaimState, mut receipt: oneshot::Receiver<Completion>, timeout: Duration) -> Result<Completion> {
    match tokio::time::timeout(timeout, &mut receipt).await {
        Ok(result) => result.context("sampler configuration was interrupted"),
        Err(_) if state.cancel() => anyhow::bail!("sampler configuration timed out"),
        Err(_) => receipt.await.context("sampler configuration was interrupted"),
    }
}

pub struct Reconfiguration {
    next: Box<Config>,
    document: Vec<u8>,
    claim: oneshot::Sender<Completion>,
    state: Arc<ClaimState>,
}

impl Reconfiguration {
    /// 仅认领未取消的配置；持久化成功后才交给采样器应用。
    /// Claim only uncancelled updates; hand them to the sampler only after persistence succeeds.
    pub fn claim_and_commit(self) -> Option<(Box<Config>, oneshot::Sender<Result<(), String>>)> {
        if !self.state.claim() {
            return None;
        }
        let (applied, completion) = oneshot::channel();
        if self.claim.send(completion).is_err() {
            return None;
        }
        if let Err(error) = crate::storage::write_private(&self.next.config_path, &self.document) {
            let _ = applied.send(Err(format!("{error:#}")));
            return None;
        }
        Some((self.next, applied))
    }
}

pub struct SyncState {
    revision: Option<String>,
    error: Option<String>,
    pub(crate) direct: crate::direct::Shared,
}

impl SyncState {
    pub fn new(cfg: &Config) -> Self {
        let revision = std::fs::read(&cfg.config_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|value| {
                value
                    .get("runtime_revision")
                    .and_then(Value::as_str)
                    .filter(|value| valid_revision(value))
                    .map(str::to_owned)
            });
        Self {
            revision,
            error: None,
            direct: crate::direct::Shared::default(),
        }
    }

    async fn exchange(&self, client: &reqwest::Client, cfg: &Config) -> Result<Reply> {
        let mut url = endpoint::derive(cfg)?.http_push;
        let path = url.path().replacen("/push/", "/config/", 1);
        url.set_path(&path);
        let targets = self.direct.snapshot();
        let latency_epoch = targets.epoch(crate::direct::Kind::Latency);
        let monitor_epoch = targets.epoch(crate::direct::Kind::Monitor);
        let request = ConfigReport {
            latency_targets_version: targets.latency_targets_version,
            monitor_targets_version: targets.monitor_targets_version,
            report: json!({
                "revision": self.revision,
                "config": RuntimeConfig::current(cfg),
                "installation": {
                    "service_tier": cfg.service_tier,
                    "config_path": cfg.collect_system_meta.then(|| cfg.config_path.to_string_lossy()),
                    "executable_path": cfg.collect_system_meta.then(|| std::env::current_exe().map(|path| path.to_string_lossy().into_owned()).unwrap_or_default()),
                    "auto_update_supported": auto_update_supported(cfg),
                },
                "error": self.error,
            }),
        };
        let response = client.post(url).timeout(std::time::Duration::from_secs(15)).json(&request).send().await.map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            return Err(crate::retry::Rejection::from_response(&response).into());
        }
        let bytes = crate::probes::read_limited(response, 8 * 1024 * 1024).await?;
        let mut reply: Reply = serde_json::from_slice(&bytes)?;
        reply.latency_epoch = latency_epoch;
        reply.monitor_epoch = monitor_epoch;
        Ok(reply)
    }

    fn apply_targets(&self, reply: &mut Reply) -> Result<bool> {
        let mut targets = self.direct.targets.lock().unwrap();
        anyhow::ensure!(reply.latency_epoch == targets.epoch(crate::direct::Kind::Latency), "latency configuration invalidated during exchange");
        anyhow::ensure!(reply.monitor_epoch == targets.epoch(crate::direct::Kind::Monitor), "monitor configuration invalidated during exchange");
        targets.apply(std::mem::take(&mut reply.targets))
    }

    pub async fn synchronize(
        &mut self,
        client: &reqwest::Client,
        cfg: &mut Config,
        signals: &mpsc::Sender<Signal>,
    ) -> Result<bool> {
        let mut reply = self.exchange(client, cfg).await?;
        let targets_changed = self.apply_targets(&mut reply)?;
        let Some(desired) = reply.runtime_config else {
            return Ok(targets_changed);
        };
        let outcome = async {
            let (next, document) = desired.config.prepare(cfg, &desired.revision)?;
            let (claim, claimed) = oneshot::channel();
            let state = Arc::new(ClaimState::default());
            let _cancel_on_drop = CancelOnDrop(state.clone());
            signals
                .send(Signal::Reconfigure(Reconfiguration { next: Box::new(next.clone()), document, claim, state: state.clone() }))
                .await
                .context("sampler configuration channel closed")?;
            let completion = wait_for_claim(&state, claimed, Duration::from_secs(45)).await?;
            completion.await.context("sampler configuration was interrupted")?
                .map_err(anyhow::Error::msg)?;
            self.direct.targets.lock().unwrap().execution_epoch += 1;
            *cfg = next;
            self.revision = Some(desired.revision);
            Ok::<_, anyhow::Error>(())
        }
        .await;
        self.error = outcome
            .as_ref()
            .err()
            .map(|error| format!("{error:#}").chars().take(256).collect());
        match self.exchange(client, cfg).await {
            Ok(mut reply) => { self.apply_targets(&mut reply)?; }
            Err(error) => tracing::warn!(error = %crate::retry::describe(&error), "configuration acknowledgement failed"),
        }
        outcome.map(|()| true)
    }
}

#[derive(Deserialize)]
struct Desired {
    revision: String,
    config: RuntimeConfig,
}
#[derive(Deserialize)]
struct Reply {
    runtime_config: Option<Desired>,
    #[serde(flatten)]
    targets: crate::direct::TargetUpdate,
    #[serde(skip)]
    latency_epoch: u64,
    #[serde(skip)]
    monitor_epoch: u64,
}

#[derive(Serialize)]
struct ConfigReport {
    #[serde(flatten)]
    report: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    latency_targets_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    monitor_targets_version: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn installation_paths_follow_system_metadata_privacy() {
        use crate::direct::tests::{read_request, respond};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = crate::config::test_config();
        cfg.endpoint = format!("http://{}", listener.local_addr().unwrap());
        cfg.config_path = std::path::PathBuf::from("private-local-config.json");
        let server = tokio::spawn(async move {
            for enabled in [false, true] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (_, body) = read_request(&mut socket).await;
                for field in ["config_path", "executable_path"] {
                    assert_eq!(body["installation"][field].is_string(), enabled, "{body}");
                    assert_eq!(body["installation"][field].is_null(), !enabled);
                }
                respond(&mut socket, 200, json!({"runtime_config":null})).await;
            }
        });
        let state = SyncState::new(&cfg);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for enabled in [false, true] {
            cfg.collect_system_meta = enabled;
            state.exchange(&client, &cfg).await.unwrap();
        }
        server.await.unwrap();
    }

    #[test]
    fn config_response_cannot_overwrite_a_stale_invalidation() {
        for kind in [crate::direct::Kind::Latency, crate::direct::Kind::Monitor] {
            let state = SyncState::new(&crate::config::test_config());
            let mut reply: Reply = serde_json::from_value(json!({
                "runtime_config":null, "monitor_targets_version":"old",
                "monitor_targets":[crate::direct::tests::monitor_target()],
                "latency_targets_version":"old",
                "latency_targets":[crate::direct::tests::latency_target()]
            })).unwrap();
            match kind {
                crate::direct::Kind::Latency => {
                    assert!(state.direct.invalidate_latency(reply.latency_epoch));
                }
                crate::direct::Kind::Monitor => {
                    assert!(state.direct.invalidate_monitors(reply.monitor_epoch));
                }
            }
            assert!(state.apply_targets(&mut reply).is_err());
            let targets = state.direct.snapshot();
            assert!(targets.latency_targets_version.is_none());
            assert!(targets.monitor_targets_version.is_none());
            assert!(targets.latency.is_empty() && targets.monitors.is_empty());
        }
    }

    #[tokio::test]
    async fn configuration_exchange_omits_missing_versions_and_applies_incremental_targets() {
        use crate::direct::tests::{latency_target, monitor_target, read_request, respond};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = crate::config::test_config();
        cfg.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for turn in 0..4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (path, body) = read_request(&mut socket).await;
                assert_eq!(path, "POST /api/public/agent/config/fixture HTTP/1.1");
                if turn == 0 {
                    assert!(body.get("latency_targets_version").is_none());
                    assert!(body.get("monitor_targets_version").is_none());
                } else {
                    assert_eq!(body["latency_targets_version"], if turn == 3 { "l2" } else { "l1" });
                    assert_eq!(body["monitor_targets_version"], "m1");
                }
                let reply = match turn {
                    0 => {
                        json!({"runtime_config":null,"latency_targets_version":"l1","latency_targets":[latency_target()],"monitor_targets_version":"m1","monitor_targets":[monitor_target()]})
                    }
                    1 => {
                        json!({"runtime_config":null,"latency_targets_version":"l1","latency_targets_unchanged":true,"monitor_targets_version":"m1","monitor_targets_unchanged":true})
                    }
                    2 => {
                        let mut target = latency_target();
                        target.target_version = "fedcba9876543210".into();
                        json!({"runtime_config":null,"latency_targets_version":"l2","latency_targets":[target],"monitor_targets_version":"m1","monitor_targets_unchanged":true})
                    }
                    _ => {
                        json!({"runtime_config":null,"latency_targets_version":"l3","latency_targets":[],"monitor_targets_version":"m2","monitor_targets":[]})
                    }
                };
                respond(&mut socket, 200, reply).await;
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let (signals, _rx) = mpsc::channel(4);
        let mut sync = SyncState::new(&cfg);
        assert!(sync.synchronize(&client, &mut cfg, &signals).await.unwrap());
        assert_eq!(sync.direct.snapshot().latency, vec![latency_target()]);
        assert_eq!(sync.direct.snapshot().monitors, vec![monitor_target()]);
        assert!(!sync.synchronize(&client, &mut cfg, &signals).await.unwrap());
        assert_eq!(sync.direct.snapshot().latency, vec![latency_target()]);
        assert_eq!(sync.direct.snapshot().monitors, vec![monitor_target()]);
        assert!(sync.synchronize(&client, &mut cfg, &signals).await.unwrap());
        let mut updated_target = latency_target();
        updated_target.target_version = "fedcba9876543210".into();
        assert_eq!(sync.direct.snapshot().latency, vec![updated_target]);
        assert_eq!(sync.direct.snapshot().monitors, vec![monitor_target()]);
        assert!(sync.synchronize(&client, &mut cfg, &signals).await.unwrap());
        assert!(
            sync.direct.snapshot().latency.is_empty() && sync.direct.snapshot().monitors.is_empty()
        );
        assert_eq!(
            sync.direct.snapshot().monitor_targets_version.as_deref(),
            Some("m2")
        );
        server.await.unwrap();
    }

    const ORIGINAL_CONFIG: &str = r#"{"sample_interval_secs":5,"report_interval_secs":60,"include_nics":[],"exclude_nics":[],"include_mounts":[],"exclude_mounts":[],"auto_update":false}"#;
    const REVISION: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn old_seven_key_payload_retains_current_collection_and_security_settings() {
        let mut cfg = crate::config::test_config();
        cfg.collect_public_ip = false;
        cfg.collect_geo = false;
        cfg.collect_containers = true;
        cfg.allow_probes = false;
        cfg.allow_commands = false;
        cfg.runtime_overrides.collect_public_ip = true;
        let desired: RuntimeConfig = serde_json::from_str(ORIGINAL_CONFIG).unwrap();
        assert!(desired.collect_public_ip.is_none() && desired.collect_containers.is_none());
        let (next, _) = desired.prepare(&cfg, REVISION).unwrap();
        assert_eq!(RuntimeConfig::current(&next), RuntimeConfig::current(&cfg));
        assert!(!next.allow_probes && !next.allow_commands);
        for field in ["allow_probes", "allow_commands"] {
            let mut remote = serde_json::to_value(RuntimeConfig::current(&cfg)).unwrap();
            remote[field] = json!(true);
            let error = serde_json::from_value::<RuntimeConfig>(remote)
                .unwrap_err()
                .to_string();
            assert!(error.contains(field) && error.contains("unknown field"));
        }
    }

    #[test]
    fn each_collection_switch_rejects_locked_changes_and_persists_unlocked_changes() {
        let mut cfg = crate::config::test_config();
        cfg.allow_probes = false;
        cfg.allow_commands = false;
        let fields = [
            "public_ip",
            "geo",
            "system_meta",
            "interfaces",
            "mounts",
            "processes",
            "gpus",
            "sensors",
            "containers",
        ];
        let original = serde_json::to_value(RuntimeConfig::current(&cfg)).unwrap();
        for field in fields {
            let name = format!("collect_{field}");
            let mut changed = original.clone();
            changed[&name] = json!(!original[&name].as_bool().unwrap());
            let desired: RuntimeConfig = serde_json::from_value(changed.clone()).unwrap();
            let lock = |cfg: &mut Config, value| match field {
                "public_ip" => cfg.runtime_overrides.collect_public_ip = value,
                "geo" => cfg.runtime_overrides.collect_geo = value,
                "system_meta" => cfg.runtime_overrides.collect_system_meta = value,
                "interfaces" => cfg.runtime_overrides.collect_interfaces = value,
                "mounts" => cfg.runtime_overrides.collect_mounts = value,
                "processes" => cfg.runtime_overrides.collect_processes = value,
                "gpus" => cfg.runtime_overrides.collect_gpus = value,
                "sensors" => cfg.runtime_overrides.collect_sensors = value,
                "containers" => cfg.runtime_overrides.collect_containers = value,
                _ => unreachable!(),
            };
            lock(&mut cfg, true);
            assert_eq!(
                desired.prepare(&cfg, REVISION).unwrap_err().to_string(),
                format!("{name} is controlled by CLI or environment")
            );
            RuntimeConfig::current(&cfg)
                .prepare(&cfg, REVISION)
                .unwrap();
            lock(&mut cfg, false);
            let (next, document) = desired.prepare(&cfg, REVISION).unwrap();
            assert_eq!(
                serde_json::to_value(RuntimeConfig::current(&next)).unwrap(),
                changed
            );
            assert!(!next.allow_probes && !next.allow_commands);
            let document: Value = serde_json::from_slice(&document).unwrap();
            assert_eq!(document[&name], changed[&name]);
            assert!(document.get("allow_probes").is_none() && document.get("allow_commands").is_none());
        }
    }

    #[test]
    fn rejects_unknown_fields_and_unsafe_intervals() {
        let valid = json!({"sample_interval_secs":5,"report_interval_secs":60,"include_nics":[],"exclude_nics":[],"include_mounts":[],"exclude_mounts":[],"auto_update":false});
        let mut config: RuntimeConfig = serde_json::from_value(valid.clone()).unwrap();
        assert!(config.validate().is_ok());
        config.sample_interval_secs = 61;
        assert!(config.validate().is_err());
        config.sample_interval_secs = 0;
        assert!(config.validate().is_err());
        let mut unsafe_value = valid;
        unsafe_value["endpoint"] = json!("https://other.invalid");
        assert!(serde_json::from_value::<RuntimeConfig>(unsafe_value).is_err());
        assert!(!valid_revision("../../config"));
    }
    fn fixture_config(path: std::path::PathBuf) -> Config {
        Config {
            endpoint: "https://example.test".into(), token: "fixture".into(),
            sample_interval_secs: 5, report_interval_secs: 60, report_interval_explicit: false, insecure: false,
            include_nics: vec![], exclude_nics: vec![], include_mounts: vec![], exclude_mounts: vec![],
            auto_update: false, log_file: None, service_tier: None,
            config_path: path, runtime_overrides: Default::default(),
            collect_public_ip: true, collect_geo: true, collect_system_meta: true, collect_interfaces: true, collect_mounts: true, collect_processes: true, allow_probes: true, allow_commands: true,
            collect_gpus: false, collect_sensors: false, collect_containers: false, container_socket: None,
        }
    }

    #[test]
    fn remote_updates_preserve_local_hardware_settings() {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).unwrap();
        let path = std::env::temp_dir().join(format!("polaris-hardware-runtime-{}.json", hex::encode(random)));
        let mut cfg = fixture_config(path);
        cfg.allow_probes = false;
        cfg.allow_commands = false;
        cfg.collect_gpus = false;
        cfg.collect_sensors = true;
        cfg.collect_containers = true;
        cfg.container_socket = Some("http://127.0.0.1:2375".into());
        std::fs::write(&cfg.config_path, br#"{"endpoint":"https://example.test","token":"fixture","collect_gpus":false,"collect_sensors":true,"collect_containers":true,"container_socket":"http://127.0.0.1:2375","allow_probes":false,"allow_commands":false}"#).unwrap();
        let mut desired = RuntimeConfig::current(&cfg);
        desired.sample_interval_secs = 10;
        let (next, document) = desired.prepare(&cfg, "0123456789abcdef0123456789abcdef").unwrap();
        assert!(!next.collect_gpus && next.collect_sensors);
        let document: Value = serde_json::from_slice(&document).unwrap();
        assert_eq!(document["collect_gpus"], false);
        assert_eq!(document["collect_sensors"], true);
        assert!(!next.allow_probes && !next.allow_commands);
        assert_eq!(document["allow_probes"], false);
        assert_eq!(document["allow_commands"], false);
        assert!(next.collect_containers);
        assert_eq!(next.container_socket, cfg.container_socket);
        assert_eq!(document["collect_containers"], true);
        assert_eq!(document["container_socket"], "http://127.0.0.1:2375");
        assert_eq!(serde_json::to_value(desired).unwrap().as_object().unwrap().len(), 16);
        std::fs::remove_file(&cfg.config_path).unwrap();
    }

    #[tokio::test]
    async fn cancelled_configuration_never_commits_and_claimed_configuration_does() {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).unwrap();
        let directory = std::env::temp_dir().join(format!("polaris-config-{}", hex::encode(random)));
        std::fs::create_dir(&directory).unwrap();
        let cfg = fixture_config(directory.join("config.json"));
        std::fs::write(&cfg.config_path, br#"{"endpoint":"https://example.test","token":"fixture"}"#).unwrap();
        let revision = "0123456789abcdef0123456789abcdef";
        let mut desired = RuntimeConfig::current(&cfg);
        desired.sample_interval_secs = 10;
        let (next, document) = desired.prepare(&cfg, revision).unwrap();
        let (claim, receipt) = oneshot::channel();
        let state = Arc::new(ClaimState::default());
        assert!(wait_for_claim(&state, receipt, Duration::from_millis(10)).await.is_err());
        assert!(Reconfiguration { next: Box::new(next.clone()), document: document.clone(), claim, state }.claim_and_commit().is_none());
        assert!(!std::fs::read_to_string(&cfg.config_path).unwrap().contains("runtime_revision"));
        let (claim, receipt) = oneshot::channel();
        let state = Arc::new(ClaimState::default());
        let (committed, applied) = Reconfiguration { next: Box::new(next), document, claim, state }.claim_and_commit().unwrap();
        assert_eq!(committed.sample_interval_secs, 10);
        applied.send(Ok(())).unwrap();
        assert!(receipt.await.unwrap().await.unwrap().is_ok());
        assert!(std::fs::read_to_string(&cfg.config_path).unwrap().contains(revision));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn explicit_local_runtime_values_cannot_be_overridden() {
        let mut cfg = fixture_config("unused".into());
        cfg.runtime_overrides.sample_interval = true;
        cfg.runtime_overrides.auto_update = true;
        let mut desired = RuntimeConfig::current(&cfg);
        desired.sample_interval_secs = 10;
        assert!(desired.prepare(&cfg, "0123456789abcdef0123456789abcdef").unwrap_err().to_string().contains("sample_interval"));
        desired.sample_interval_secs = 5;
        desired.auto_update = true;
        assert!(desired.prepare(&cfg, "0123456789abcdef0123456789abcdef").unwrap_err().to_string().contains("auto_update"));
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_waits_for_a_claim_that_won_before_receipt_delivery() {
        let state = Arc::new(ClaimState::default());
        let (claim, receipt) = oneshot::channel();
        let waiting_state = state.clone();
        let waiter = tokio::spawn(async move {
            let completion = wait_for_claim(&waiting_state, receipt, Duration::from_secs(45)).await?;
            completion.await.context("completion interrupted")?.map_err(anyhow::Error::msg)
        });
        tokio::task::yield_now().await;
        assert!(state.claim());
        tokio::time::advance(Duration::from_secs(45)).await;
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        let (applied, completion) = oneshot::channel();
        claim.send(completion).unwrap();
        applied.send(Ok(())).unwrap();
        assert!(waiter.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn aborting_waiter_cancels_an_unclaimed_queued_configuration() {
        let state = Arc::new(ClaimState::default());
        let (claim, receipt) = oneshot::channel();
        let guard = CancelOnDrop(state.clone());
        let waiter_state = state.clone();
        let waiter = tokio::spawn(async move {
            let _guard = guard;
            wait_for_claim(&waiter_state, receipt, Duration::from_secs(45)).await
        });
        tokio::task::yield_now().await;
        waiter.abort();
        assert!(waiter.await.is_err());
        let cfg = fixture_config("unused".into());
        assert!(Reconfiguration { next: Box::new(cfg), document: vec![], claim, state }.claim_and_commit().is_none());
    }

    #[test]
    fn locked_filter_lists_compare_members_not_order_or_duplicates() {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).unwrap();
        let path = std::env::temp_dir().join(format!("polaris-filter-{}", hex::encode(random)));
        let mut cfg = fixture_config(path);
        cfg.include_nics = vec!["eth0".into(), "eth1".into(), "eth0".into()];
        cfg.exclude_nics = vec!["lo".into(), "docker".into(), "lo".into()];
        cfg.include_mounts = vec!["/".into(), "/data".into(), "/".into()];
        cfg.exclude_mounts = vec!["/tmp".into(), "/proc".into(), "/tmp".into()];
        cfg.runtime_overrides.include_nics = true;
        cfg.runtime_overrides.exclude_nics = true;
        cfg.runtime_overrides.include_mounts = true;
        cfg.runtime_overrides.exclude_mounts = true;
        let mut desired = RuntimeConfig::current(&cfg);
        desired.include_nics = vec!["eth1".into(), "eth0".into()];
        desired.exclude_nics = vec!["docker".into(), "lo".into()];
        desired.include_mounts = vec!["/data".into(), "/".into()];
        desired.exclude_mounts = vec!["/proc".into(), "/tmp".into()];
        desired.report_interval_secs = 120;
        let revision = "0123456789abcdef0123456789abcdef";
        let (next, _) = desired.prepare(&cfg, revision).unwrap();
        assert_eq!(next.report_interval_secs, 120);
        assert_eq!(next.include_nics, cfg.include_nics);
        assert_eq!(next.exclude_nics, cfg.exclude_nics);
        assert_eq!(next.include_mounts, cfg.include_mounts);
        assert_eq!(next.exclude_mounts, cfg.exclude_mounts);
        for field in 0..4 {
            let mut changed = desired.clone();
            match field {
                0 => changed.include_nics.push("ETH0".into()),
                1 => changed.exclude_nics.push("extra".into()),
                2 => changed.include_mounts.push("/DATA".into()),
                _ => changed.exclude_mounts.push("/extra".into()),
            }
            assert!(changed.prepare(&cfg, revision).is_err());
        }
    }

}

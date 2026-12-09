mod dns;
mod direct;
pub(crate) use direct::{execute_latency, execute_monitor};
mod http_chain;
#[cfg(test)]
mod integration_tests;
#[cfg(test)]
mod http_tests;
mod middleware;
mod transport;
mod websocket;

use std::{
    collections::VecDeque,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, oneshot},
    time::Instant as TokioInstant,
};
use url::Url;

use crate::{
    commands::{self, Action, Command, CommandResultBody, Signal},
    config::Config,
    probe_addons::{AddonRequest, AddonResults},
    retry::{Rejection, Retry},
    rpc::endpoint,
    updater::UpdateResult,
};

const MAX_JOBS: usize = 4;
const MAX_BODY: usize = 1024 * 1024;
const MAX_QUEUE: usize = 128;
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(60);
const MAX_IDLE_POLL_INTERVAL: Duration = Duration::from_secs(120);
const CONFIG_SYNC_ACTIVE_INTERVAL: Duration = Duration::from_secs(60);
const CONFIG_SYNC_IDLE_INTERVAL: Duration = Duration::from_secs(120);
const RESULT_RETRY_INTERVAL: Duration = Duration::from_secs(5);

const UNSUPERVISED: &str = "refused: nothing supervises this agent, so exiting would stop monitoring until someone starts it by hand";

#[derive(Default)]
struct IdleBackoff {
    consecutive_idle: u8,
}

impl IdleBackoff {
    fn next_interval(&mut self, active: bool) -> Duration {
        self.consecutive_idle = if active {
            0
        } else {
            (self.consecutive_idle + 1).min(3)
        };
        match self.consecutive_idle {
            0 | 1 => POLL_INTERVAL,
            2 => IDLE_POLL_INTERVAL,
            _ => MAX_IDLE_POLL_INTERVAL,
        }
    }
}

struct ConfigSyncSchedule {
    next_config_sync: TokioInstant,
    needs_active_interval: bool,
}

impl ConfigSyncSchedule {
    fn new(now: TokioInstant) -> Self {
        Self {
            next_config_sync: now,
            needs_active_interval: true,
        }
    }

    fn success(&mut self, now: TokioInstant, changed: bool) {
        let interval = if self.needs_active_interval || changed {
            CONFIG_SYNC_ACTIVE_INTERVAL
        } else {
            CONFIG_SYNC_IDLE_INTERVAL
        };
        self.next_config_sync = now + interval;
        self.needs_active_interval = false;
    }

    fn fail(&mut self, retry_at: TokioInstant) {
        self.next_config_sync = retry_at;
        self.needs_active_interval = true;
    }
}

#[derive(Clone, Deserialize)]
struct Job {
    addons: AddonRequest,
    run_id: String,
    monitor_id: String,
    #[serde(flatten)]
    probe: Probe,
    lease_expires_at: u64,
    lease_token: String,
}

impl std::ops::Deref for Job {
    type Target = Probe;
    fn deref(&self) -> &Probe { &self.probe }
}

impl std::ops::DerefMut for Job {
    fn deref_mut(&mut self) -> &mut Probe { &mut self.probe }
}

#[derive(Clone, Deserialize)]
struct Probe {
    target: String,
    #[serde(rename = "type")]
    kind: String,
    method: String,
    options: Value,
    expected_status: String,
    keyword: Option<String>,
    timeout_ms: u64,
    #[serde(default)]
    warn_days: u32,
}

#[derive(Clone, Serialize)]
struct ResultBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    steps: Option<Vec<http_chain::StepResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    days_left: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    records: Option<Vec<String>>,
    addons: AddonResults,
    run_id: String,
    lease_token: String,
    observed_at: u64,
    status: u8,
    status_code: u16,
    latency_ms: u64,
    message: String,
}

#[derive(Default)]
struct Outcome {
    steps: Option<Vec<http_chain::StepResult>>,
    days_left: Option<f64>,
    records: Option<Vec<String>>,
    latency_ms: Option<u64>,
    status: u8,
    status_code: u16,
    message: String,
}

fn target_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(std::sync::Arc::new(transport::PublicResolver))
        .user_agent(concat!("polaris-agent/", env!("CARGO_PKG_VERSION")))
}

/// 轮询探测任务和控制命令，并通过独立上传循环回传结果。
/// Poll probe jobs and control commands; return results through a separate upload loop.
pub async fn run(cfg: Config, signals: mpsc::Sender<Signal>) {
    tokio::select! {
        _ = run_control(cfg, signals) => {},
        _ = crate::shutdown::wait() => {},
    }
}

async fn run_control(cfg: Config, signals: mpsc::Sender<Signal>) {
    let configuration = crate::runtime_config::SyncState::new(&cfg);
    run_control_with_state(cfg, signals, configuration).await;
}

async fn run_control_with_state(mut cfg: Config, signals: mpsc::Sender<Signal>, mut configuration: crate::runtime_config::SyncState) {
    let (jobs_url, results_url, commands_url) = match job_urls(&cfg) {
        Ok(urls) => urls,
        Err(error) => {
            tracing::error!(error = %crate::retry::describe(&error), "cannot configure Agent job endpoints");
            return;
        }
    };
    let control_client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(cfg.insecure)
        .user_agent(concat!("polaris-agent/", env!("CARGO_PKG_VERSION")))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            tracing::error!(%error, "cannot initialize Agent control client");
            return;
        }
    };
    // 目标探测使用独立客户端，不继承控制面允许的不安全 TLS 设置。
    // Probe targets with a separate client that does not inherit insecure control-plane TLS settings.
    let target_client = match target_client_builder().build() {
        Ok(client) => client,
        Err(error) => {
            tracing::error!(%error, "cannot initialize probe target client");
            return;
        }
    };
    let (result_tx, result_rx) = mpsc::channel(MAX_QUEUE);
    let mut uploads = tokio::task::JoinSet::new();
    uploads.spawn(upload_loop(control_client.clone(), results_url, result_rx));
    let (command_tx, command_rx) = mpsc::channel(MAX_QUEUE);
    // 命令回执独立上传；退出请求交由主循环处理。
    // Upload command receipts independently; the main loop handles exit requests.
    uploads.spawn(upload_loop(
        control_client.clone(),
        commands_url,
        command_rx,
    ));
    let mut polling = Retry::new(POLL_INTERVAL, Duration::from_secs(300));
    let mut config_retry = Retry::new(POLL_INTERVAL, Duration::from_secs(300));
    let mut idle_backoff = IdleBackoff::default();
    let now = TokioInstant::now();
    let mut next_poll = now;
    let mut config_schedule = ConfigSyncSchedule::new(now);
    let direct_cfg = cfg.clone();
    let shared = configuration.direct.clone();
    let direct_run = crate::direct::run(&direct_cfg, target_client.clone(), shared.clone(), signals.clone());
    let control = async {
        let mut workers = tokio::task::JoinSet::new();
        loop {
            let next_poll_wake = next_poll.max(polling.deadline());
            let next_config_wake = config_schedule.next_config_sync.max(config_retry.deadline());
            let wake = if workers.is_empty() && shared.snapshot().poll_jobs(&cfg) { next_poll_wake.min(next_config_wake) } else { next_config_wake };
            tokio::select! {
                _ = tokio::time::sleep_until(wake) => {},
                Some(result) = workers.join_next(), if !workers.is_empty() => {
                    if let Err(error) = result { tracing::warn!(%error, "job worker failed"); }
                    continue;
                },
                _ = shared.resync.notified() => {
                    config_schedule.next_config_sync = TokioInstant::now();
                    config_retry.success("stale monitor configuration");
                }
            }
            let mut config_changed = false;
            if TokioInstant::now() >= config_schedule.next_config_sync && config_retry.ready() {
                match configuration
                    .synchronize(&control_client, &mut cfg, &signals)
                    .await
                {
                    Ok(changed) => {
                        config_changed = changed;
                        config_retry.success("configuration exchange");
                        let now = TokioInstant::now();
                        config_schedule.success(now, changed);
                        if changed {
                            workers.shutdown().await;
                            next_poll = next_poll.min(now + idle_backoff.next_interval(true));
                        }
                    }
                    Err(error) => {
                        config_retry.fail(&error, "configuration exchange");
                        config_schedule.fail(config_retry.deadline());
                    }
                }
            }
            if !workers.is_empty() || !shared.snapshot().poll_jobs(&cfg) || TokioInstant::now() < next_poll || !polling.ready() {
                continue;
            }
            let fetched = async {
                let response = control_client
                    .get(jobs_url.clone())
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await
                    .map_err(reqwest::Error::without_url)?;
                if !response.status().is_success() {
                    return Err(Rejection::from_response(&response).into());
                }
                let bytes = read_limited(response, MAX_BODY).await?;
                let mut valid = decode_jobs(&bytes)?;
                if !cfg.allow_probes || shared.snapshot().direct_supported() { valid.clear(); }
                Ok::<_, anyhow::Error>((bytes, valid))
            };
            let fetched = tokio::select! {
                fetched = fetched => fetched,
                _ = shared.resync.notified() => {
                    config_schedule.next_config_sync = TokioInstant::now();
                    config_retry.success("stale monitor configuration");
                    continue;
                }
            };
            let (bytes, valid) = match fetched {
                Ok(result) => {
                    polling.success("job polling");
                    result
                }
                Err(error) => {
                    polling.fail(&error, "job polling");
                    continue;
                }
            };
            let command_count = if cfg.allow_commands { commands::decode_commands(&bytes).len() } else { 0 };
            let active = !valid.is_empty() || command_count > 0 || config_changed;
            next_poll = TokioInstant::now() + if shared.snapshot().direct_supported() && command_count == 0 {
                MAX_IDLE_POLL_INTERVAL
            } else { idle_backoff.next_interval(active) };
            let command_tx = command_tx.clone();
            let signals = signals.clone();
            let cfg = cfg.clone();
            let target_client = target_client.clone();
            let result_tx = result_tx.clone();
            workers.spawn(async move {
                let (_, superseded) = handle_commands(&bytes, &command_tx, &signals, &cfg).await;
                if superseded { return; }
                let mut completed = stream::iter(valid)
                    .map(|job| {
                        let client = target_client.clone();
                        async move { execute(&client, job).await }
                    })
                    .buffer_unordered(MAX_JOBS);
                forward_completed(&mut completed, &result_tx).await;
            });
        }
    };
    tokio::join!(control, direct_run);
}

/// Decoded command count and whether a command supersedes this batch's jobs.
/// 返回解码命令数及命令是否使同批探测任务失效。
async fn handle_commands(
    bytes: &[u8],
    results: &mpsc::Sender<PendingCommand>,
    signals: &mpsc::Sender<Signal>,
    cfg: &Config,
) -> (usize, bool) {
    if !cfg.allow_commands { return (0, false); }
    let commands = commands::decode_commands(bytes);
    let count = commands.len();
    for command in commands {
        if run_command(&command, results, signals, cfg).await {
            return (count, true);
        }
    }
    (count, false)
}

async fn run_command(
    command: &Command,
    results: &mpsc::Sender<PendingCommand>,
    signals: &mpsc::Sender<Signal>,
    cfg: &Config,
) -> bool {
    if !cfg.allow_commands { return false; }
    let (body, ends_process) = match command.action {
        Action::ReReport => match signals.send(Signal::ReReport).await {
            Ok(()) => (ack(command, "a fresh basicReport was requested"), false),
            Err(_) => return false,
        },
        // Checked before the download, not after: an unsupervised agent has no
        // use for a binary it must not start running.
        // 下载前检查：无守护进程的 Agent 无法启动新二进制，无需下载。
        Action::Restart | Action::Upgrade
            if !commands::is_supervised(cfg.service_tier.as_deref()) =>
        {
            (refuse(command), false)
        }
        Action::Restart => {
            match crate::restart::prepare(cfg).await {
                Ok(()) => (ack(command, "restart handoff prepared"), true),
                Err(error) => (fail(command, format!("restart failed: {error:#}")), false),
            }
        }
        Action::Upgrade => run_update(command, cfg).await,
        Action::CheckUpdate => (run_check(command).await, false),
    };
    if !ends_process {
        let _ = results.send(PendingCommand::report(body)).await;
        return false;
    }
    // 先排队回执再请求退出；主循环最多等待 EXIT_DELIVERY_GRACE，并不保证送达。
    // Queue the receipt before requesting exit; the main loop waits up to EXIT_DELIVERY_GRACE without guaranteeing delivery.
    let (delivered, receipt) = oneshot::channel();
    if results
        .send(PendingCommand::report_then(body, delivered))
        .await
        .is_err()
    {
        return false;
    }
    let _ = signals.send(Signal::Exit(receipt)).await;
    true
}

/// Returns the answer and whether the process must exit for it to take effect.
/// 返回命令结果及其生效是否需要退出进程。
async fn run_update(command: &Command, cfg: &Config) -> (CommandResultBody, bool) {
    let update_config = cfg.clone();
    // 同步下载放到阻塞线程池，避免占用异步执行线程。
    // Move synchronous downloads to the blocking pool to avoid occupying an async worker.
    let outcome = crate::updater::update_running(update_config).await;
    match outcome {
        // Applied has already replaced the binary, so continuing would run the
        // old image from memory against a new file on disk.
        // 更新已替换磁盘上的程序；继续运行会使内存中的旧程序与新文件不一致。
        Ok(UpdateResult::Applied) => (
            ack(command, "update applied; restarting into the new binary"),
            true,
        ),
        Ok(UpdateResult::AlreadyCurrent) => {
            (ack(command, "already running the newest release"), false)
        }
        Ok(UpdateResult::RestartPending) => (
            ack(
                command,
                "verified update ready; the update helper will restart this Agent",
            ),
            true,
        ),
        Ok(UpdateResult::Staged) => (
            ack(
                command,
                "release staged; it needs a manual replacement of the binary",
            ),
            false,
        ),
        Err(err) => (fail(command, format!("update failed: {err}")), false),
    }
}

async fn run_check(command: &Command) -> CommandResultBody {
    let outcome = crate::updater::check_async().await;
    match outcome {
        Ok(check) if check.available => ack(
            command,
            &format!("update available: {} -> {}", check.current, check.latest),
        ),
        Ok(check) => ack(command, &format!("up to date ({})", check.current)),
        Err(err) => fail(command, format!("check failed: {err}")),
    }
}

fn ack(command: &Command, message: &str) -> CommandResultBody {
    CommandResultBody {
        id: command.id.clone(),
        lease_token: command.lease_token.clone(),
        ok: true,
        message: message.into(),
    }
}

fn refuse(command: &Command) -> CommandResultBody {
    fail(command, UNSUPERVISED)
}

fn fail(command: &Command, message: impl Into<String>) -> CommandResultBody {
    CommandResultBody {
        id: command.id.clone(),
        lease_token: command.lease_token.clone(),
        ok: false,
        message: message.into().chars().take(512).collect(),
    }
}

async fn forward_completed<S>(completed: &mut S, sender: &mpsc::Sender<ResultBody>)
where
    S: futures_util::Stream<Item = Option<ResultBody>> + Unpin,
{
    while let Some(result) = completed.next().await {
        if let Some(result) = result {
            if sender.send(result).await.is_err() {
                break;
            }
        }
    }
}

/// 探测结果与命令回执共用上传策略，各自使用独立队列。
/// Probe results and command receipts share an upload policy, with separate queues.
trait Reportable: serde::Serialize + Send + 'static {
    fn ack(body: &[u8]) -> Result<()>;

    /// Called once the server has accepted this answer.
    /// 服务端接受此结果后调用。
    fn delivered(self);
}

impl Reportable for ResultBody {
    fn ack(body: &[u8]) -> Result<()> {
        parse_result_ack(body)
    }

    fn delivered(self) {}
}

/// A command answer, with the receipt the exit waits on.
/// 命令结果及退出操作等待的回执。
struct PendingCommand {
    body: CommandResultBody,
    delivered: Option<oneshot::Sender<()>>,
}

impl Serialize for PendingCommand {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.body.serialize(serializer)
    }
}

impl PendingCommand {
    fn report(body: CommandResultBody) -> Self {
        Self {
            body,
            delivered: None,
        }
    }

    fn report_then(body: CommandResultBody, delivered: oneshot::Sender<()>) -> Self {
        Self {
            body,
            delivered: Some(delivered),
        }
    }
}

impl Reportable for PendingCommand {
    fn ack(body: &[u8]) -> Result<()> {
        parse_command_ack(body)
    }

    fn delivered(self) {
        if let Some(delivered) = self.delivered {
            let _ = delivered.send(());
        }
    }
}

async fn upload_loop<T: Reportable>(
    client: reqwest::Client,
    url: Url,
    mut incoming: mpsc::Receiver<T>,
) {
    let mut pending = VecDeque::new();
    let mut retrying = false;
    let mut retry = Retry::new(RESULT_RETRY_INTERVAL, Duration::from_secs(300));
    let mut closed = false;
    loop {
        if pending.is_empty() {
            match incoming.recv().await {
                Some(result) => pending.push_back(result),
                None => return,
            }
        }
        if !retrying {
            match upload_pending(&client, &url, &mut pending).await {
                Err(error) => {
                    retry.fail(&error, "result delivery");
                    retrying = true;
                }
                Ok(()) => {
                    retry.success("result delivery");
                    if closed {
                        return;
                    }
                    continue;
                }
            }
        }
        tokio::select! {
            result = incoming.recv(), if !closed && pending.len() < MAX_QUEUE => match result {
                Some(result) => pending.push_back(result),
                None => closed = true,
            },
            _ = tokio::time::sleep_until(retry.deadline()) => retrying = false,
        }
    }
}

async fn upload_pending<T: Reportable>(
    client: &reqwest::Client,
    url: &Url,
    pending: &mut VecDeque<T>,
) -> Result<()> {
    while let Some(result) = pending.front() {
        let response = client
            .post(url.clone())
            .json(result)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("probe result upload failed")?;
        if !response.status().is_success() {
            let rejection = Rejection::from_response(&response);
            let status = response.status();
            let body = read_limited(response, 4096).await;
            if let Ok(body) = body {
                if invalidated_lease(status.as_u16(), &body) {
                    pending.pop_front();
                    tracing::warn!(
                        http_status = status.as_u16(),
                        "discarded result for invalidated probe lease"
                    );
                    continue;
                }
            }
            return Err(rejection.into());
        }
        let body = read_limited(response, 4096).await?;
        T::ack(&body)?;
        if let Some(delivered) = pending.pop_front() {
            delivered.delivered();
        }
    }
    Ok(())
}

fn invalidated_lease(status: u16, body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    matches!(
        (status, value.get("error").and_then(Value::as_str)),
        (409, Some("stale")) | (404, Some("not_found"))
    )
}

async fn execute(client: &reqwest::Client, job: Job) -> Option<ResultBody> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis() as u64;
    // 从剩余租约中预留一秒，再限制主检查和附加检查的共同截止时间。
    // Reserve one second from the remaining lease, then bound the shared primary and add-on deadline.
    let budget = job.timeout_ms.min(
        job.lease_expires_at
            .saturating_sub(now_ms)
            .saturating_sub(1000),
    );
    if budget == 0 {
        return None;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(budget);
    let (outcome, addons) = tokio::join!(
        execute_primary(client, &job, deadline),
        crate::probe_addons::run(client, &job.addons, deadline)
    );
    Some(ResultBody {
        steps: outcome.steps,
        days_left: outcome.days_left,
        records: outcome.records,
        addons,
        run_id: job.run_id,
        lease_token: job.lease_token,
        observed_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        status: outcome.status,
        status_code: outcome.status_code,
        latency_ms: outcome.latency_ms.unwrap(),
        message: crate::util::bounded_text(&outcome.message, 512),
    })
}

async fn execute_primary(client: &reqwest::Client, job: &Probe, deadline: TokioInstant) -> Outcome {
    let start = Instant::now();
    let primary = async {
        if job.kind == "http_chain" {
            return (
                http_chain::run(&job.options, deadline).await,
                start.elapsed(),
            );
        }
        let outcome = tokio::time::timeout_at(deadline, run_target(client, job))
            .await
            .unwrap_or(Outcome {
                status: 0,
                status_code: 0,
                message: if middleware::KINDS.contains(&job.kind.as_str()) {
                    "middleware check timed out"
                } else {
                    "probe timed out"
                }
                .into(),
                ..Default::default()
            });
        (outcome, start.elapsed())
    };
    let (outcome, primary_elapsed) = primary.await;
    let mut status = outcome.status;
    let mut message = outcome.message;
    if outcome.status == 1 && job.kind != "http_chain" {
        if let Some(limit) = job
            .options
            .get("maxLatencyMs")
            .and_then(Value::as_f64)
            .filter(|limit| limit.is_finite() && *limit > 0.0)
        {
            if primary_elapsed.as_secs_f64() * 1000.0 > limit {
                status = 2;
                message = "response exceeded latency threshold".into();
            }
        }
    }
    Outcome { status, message, latency_ms: Some(outcome.latency_ms.unwrap_or(primary_elapsed.as_millis().min(3_600_000) as u64)), ..outcome }
}

async fn run_target(client: &reqwest::Client, job: &Probe) -> Outcome {
    match job.kind.as_str() {
        "http_chain" => {
            return http_chain::run(
                &job.options,
                tokio::time::Instant::now() + Duration::from_millis(job.timeout_ms),
            )
            .await
        }
        kind if middleware::KINDS.contains(&kind) => {
            return match middleware::check(kind, &job.target, &job.options).await {
                Ok(()) => Outcome {
                    status: 1,
                    ..Default::default()
                },
                Err(error) => {
                    let message = error.to_string();
                    down(&if matches!(
                        message.as_str(),
                        "destination blocked" | "destination unavailable"
                    ) {
                        message
                    } else {
                        format!("{kind} check failed")
                    })
                }
            }
        }
        "dns" => return dns::check(client, &job.target, &job.options["dns"]).await,
        "tls" => return run_tls(job).await,
        "websocket" => {
            return match websocket::check(job).await {
                Ok(()) => Outcome {
                    status: 1,
                    ..Default::default()
                },
                Err(error) => down(&error.to_string()),
            }
        }
        "http" | "tcp" | "udp" | "icmp" => {}
        _ => return down("monitor is not actively probeable"),
    }
    if job.kind == "udp" || job.kind == "icmp" {
        let result = if job.kind == "udp" {
            crate::probe_network::udp(&job.target, &job.options).await
        } else {
            crate::probe_network::icmp(&job.target).await
        };
        return match result {
            Ok(()) => Outcome {
                status: 1,
                status_code: 0,
                message: String::new(),
                ..Default::default()
            },
            Err(error) => down(&format!(
                "{} probe failed: {error}",
                job.kind.to_uppercase()
            )),
        };
    }
    if job.kind == "tcp" {
        return run_tcp(job).await;
    }
    let response = match run_http(client, job).await {
        Ok(response) => response,
        Err(_) => return down("HTTP request failed"),
    };
    let code = response.status().as_u16();
    let header_value = job
        .options
        .get("headerName")
        .and_then(Value::as_str)
        .and_then(|name| response.headers().get(name))
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if !expected_status(&job.expected_status, code) {
        return Outcome {
            status: 0,
            status_code: code,
            message: format!("HTTP {code} not in configured status"),
            ..Default::default()
        };
    }
    let keyword = job.keyword.as_deref().unwrap_or("");
    let json_path = job.options.get("jsonPath").and_then(Value::as_str);
    let header_name = job.options.get("headerName").and_then(Value::as_str);
    let mut message = String::new();
    if !keyword.is_empty() || json_path.is_some() {
        let bytes = match read_limited(response, MAX_BODY).await {
            Ok(bytes) => bytes,
            Err(_) => {
                return Outcome {
                    status: 0,
                    status_code: code,
                    message: "response body unavailable or too large".into(),
                    ..Default::default()
                }
            }
        };
        let body = String::from_utf8_lossy(&bytes);
        if !keyword.is_empty() && !body.contains(keyword) {
            message = "configured keyword not found".into();
        }
        if let Some(path) = json_path {
            let parsed: Value = match serde_json::from_slice(&bytes) {
                Ok(v) => v,
                Err(_) => {
                    return Outcome {
                        status: 0,
                        status_code: code,
                        message: "response body is not JSON".into(),
                        ..Default::default()
                    }
                }
            };
            let expected = job
                .options
                .get("jsonExpected")
                .and_then(Value::as_str)
                .unwrap_or("");
            if json_at(&parsed, path).map(value_text).as_deref() != Some(expected) {
                message = "configured JSON value did not match".into();
            }
        }
    }
    if header_name.is_some() {
        let expected = job
            .options
            .get("headerExpected")
            .and_then(Value::as_str)
            .unwrap_or("");
        match header_value.as_deref() {
            Some(value) if expected.is_empty() || value.contains(expected) => (),
            _ => message = "configured response header did not match".into(),
        }
    }
    Outcome {
        status: u8::from(message.is_empty()),
        status_code: code,
        message,
        ..Default::default()
    }
}

async fn run_tls(job: &Probe) -> Outcome {
    let result = async {
        let (host, port) = transport::host_port(&job.target, None)?;
        let name = transport::text(&job.options, "serverName");
        crate::probe_addons::ssl::primary(
            &host,
            port,
            if name.is_empty() { &host } else { name },
            job.warn_days,
            transport::roots(),
        )
        .await
    }
    .await;
    match result {
        Ok(reading) => Outcome {
            status: reading.status,
            days_left: reading.days_left,
            message: reading.message,
            ..Default::default()
        },
        Err(error) => down(&error.to_string()),
    }
}

async fn run_http(client: &reqwest::Client, job: &Probe) -> Result<reqwest::Response> {
    let mut request = client.request(
        reqwest::Method::from_bytes(job.method.as_bytes())?,
        &job.target,
    );
    if let Some(headers) = job.options.get("headers").and_then(Value::as_object) {
        for (key, value) in headers {
            if let Some(value) = value.as_str() {
                request = request.header(key, value);
            }
        }
    }
    if let Some(auth) = job.options.get("auth") {
        match auth.get("type").and_then(Value::as_str) {
            Some("bearer") => {
                request =
                    request.bearer_auth(auth.get("token").and_then(Value::as_str).unwrap_or(""))
            }
            Some("basic") => {
                request = request.basic_auth(
                    auth.get("username").and_then(Value::as_str).unwrap_or(""),
                    Some(auth.get("password").and_then(Value::as_str).unwrap_or("")),
                )
            }
            _ => (),
        }
    }
    if let Some(body) = job.options.get("body").and_then(Value::as_str) {
        if !body.is_empty() {
            request = request.body(body.to_owned());
        }
    }
    let mut request = request.build()?;
    let deadline = TokioInstant::now() + Duration::from_millis(job.timeout_ms);
    tokio::time::timeout_at(deadline, async {
        for hop in 0..=5 {
            let url = http_chain::config::chain_url(request.url().as_str())?;
            http_chain::config::public_url(&url)?;
            *request.timeout_mut() = Some(deadline.saturating_duration_since(TokioInstant::now()));
            let response = client.execute(request.try_clone().context("HTTP body cannot be replayed")?)
                .await.map_err(reqwest::Error::without_url)?;
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            let Some(location) = response.headers().get(reqwest::header::LOCATION) else { return Ok(response); };
            anyhow::ensure!(hop < 5, "too many HTTP redirects");
            let next = url.join(location.to_str()?)?;
            redirect_request(&mut request, next, response.status().as_u16())?;
        }
        unreachable!()
    }).await.context("HTTP probe timed out")?
}

fn redirect_request(request: &mut reqwest::Request, next: Url, status: u16) -> Result<()> {
    http_chain::config::chain_url(next.as_str())?;
    http_chain::config::public_url(&next)?;
    anyhow::ensure!(request.url().scheme() != "https" || next.scheme() != "http", "HTTPS downgrade blocked");
    let cross_origin = request.url().origin() != next.origin();
    if cross_origin {
        request.headers_mut().clear();
    }
    if cross_origin || (status == 303 && request.method() != reqwest::Method::HEAD)
        || (matches!(status, 301 | 302) && request.method() == reqwest::Method::POST)
    {
        *request.body_mut() = None;
        if request.method() != reqwest::Method::HEAD { *request.method_mut() = reqwest::Method::GET; }
        for name in [reqwest::header::CONTENT_LENGTH, reqwest::header::CONTENT_TYPE, reqwest::header::TRANSFER_ENCODING] {
            request.headers_mut().remove(name);
        }
    }
    *request.url_mut() = next;
    Ok(())
}

#[cfg(test)]
fn fixture_http_client() -> reqwest::Client {
    target_client_builder()
        .resolve("fixture.example.com", "127.0.0.1:0".parse().unwrap())
        .build().unwrap()
}

async fn run_tcp(job: &Probe) -> Outcome {
    let target = job.target.strip_prefix("tcp://").unwrap_or(&job.target);
    let parsed = if let Some(v6) = target.strip_prefix('[').and_then(|v| v.split_once("]:")) {
        (v6.0.to_owned(), v6.1.parse::<u16>().ok())
    } else if let Some((host, port)) = target.rsplit_once(':') {
        (host.to_owned(), port.parse::<u16>().ok())
    } else {
        return down("invalid TCP target");
    };
    let Some(port) = parsed.1.filter(|p| *p > 0) else {
        return down("invalid TCP port");
    };
    let addrs = match tokio::net::lookup_host((parsed.0.as_str(), port)).await {
        Ok(addrs) => addrs.collect::<Vec<_>>(),
        Err(_) => return down("TCP host did not resolve"),
    };
    if addrs.is_empty() {
        return down("TCP host did not resolve");
    }
    let mut stream = None;
    for addr in addrs {
        if let Ok(connected) = TcpStream::connect(addr).await {
            stream = Some(connected);
            break;
        }
    }
    let Some(mut stream) = stream else {
        return down("TCP connection failed");
    };
    if let Some(send) = job
        .options
        .get("send")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let line = if send.ends_with(['\r', '\n']) {
            send.to_owned()
        } else {
            format!("{send}\r\n")
        };
        if stream.write_all(line.as_bytes()).await.is_err() {
            return down("TCP write failed");
        }
    }
    if let Some(expect) = job
        .options
        .get("expect")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let mut banner = Vec::with_capacity(512);
        let mut chunk = [0u8; 512];
        while banner.len() < 4096 {
            let count = match stream.read(&mut chunk).await {
                Ok(n) => n,
                Err(_) => return down("TCP read failed"),
            };
            if count == 0 {
                break;
            }
            banner.extend_from_slice(&chunk[..count]);
            if String::from_utf8_lossy(&banner).contains(expect) {
                break;
            }
        }
        if !String::from_utf8_lossy(&banner).contains(expect) {
            return down("configured TCP response was not found");
        }
    }
    Outcome {
        status: 1,
        status_code: 0,
        message: String::new(),
        ..Default::default()
    }
}

pub(crate) async fn read_limited(response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk
            .map_err(reqwest::Error::without_url)
            .context("response body read failed")?;
        if body.len() + chunk.len() > limit {
            anyhow::bail!("response body too large")
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn valid_job(job: &Job) -> bool {
    if job.run_id.is_empty()
        || job.run_id.len() > 256
        || job.monitor_id.is_empty()
        || job.lease_token.is_empty()
        || job.lease_token.len() > 256
        || job.timeout_ms == 0
        || job.timeout_ms > 3_600_000
    {
        return false;
    }
    if job.kind == "http" {
        return Url::parse(&job.target)
            .map(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
            .unwrap_or(false)
            && !job.method.is_empty()
            && job.method.len() <= 32;
    }
    matches!(
        job.kind.as_str(),
        "tcp"
            | "udp"
            | "icmp"
            | "http_chain"
            | "redis"
            | "postgres"
            | "mysql"
            | "grpc"
            | "smtp"
            | "imap"
            | "mqtt"
            | "dns"
            | "tls"
            | "websocket"
    ) && !job.target.is_empty()
        && job.target.len() <= if job.kind == "http_chain" { 8192 } else { 1024 }
}

fn job_urls(cfg: &Config) -> Result<(Url, Url, Url)> {
    let push = endpoint::derive(cfg)?.http_push;
    let jobs = Url::parse(&push.as_str().replacen("/push/", "/jobs/", 1))?;
    let results = Url::parse(&push.as_str().replacen("/push/", "/results/", 1))?;
    let commands = Url::parse(&format!(
        "{}/result",
        push.as_str().replacen("/push/", "/commands/", 1)
    ))?;
    Ok((jobs, results, commands))
}

fn parse_result_ack(body: &[u8]) -> Result<()> {
    let ack: Value =
        serde_json::from_slice(body).context("invalid probe result acknowledgement")?;
    if ack.get("ok").and_then(Value::as_bool) != Some(true)
        || ack.get("duplicate").and_then(Value::as_bool).is_none()
    {
        anyhow::bail!("probe result was not acknowledged")
    }
    Ok(())
}

fn parse_command_ack(body: &[u8]) -> Result<()> {
    let ack: Value =
        serde_json::from_slice(body).context("invalid command result acknowledgement")?;
    if ack.get("ok").and_then(Value::as_bool) != Some(true) {
        anyhow::bail!("command result was not acknowledged")
    }
    Ok(())
}

fn decode_jobs(body: &[u8]) -> Result<Vec<Job>> {
    let response: Value = serde_json::from_slice(body).context("invalid probe job response")?;
    let jobs = response
        .get("jobs")
        .and_then(Value::as_array)
        .context("probe job response has no jobs array")?;
    Ok(jobs
        .iter()
        .take(MAX_JOBS)
        .filter_map(|item| serde_json::from_value(item.clone()).ok())
        .filter(valid_job)
        .collect())
}

fn expected_status(spec: &str, code: u16) -> bool {
    spec.split(',').any(|part| {
        let part = part.trim();
        if let Some((a, b)) = part.split_once('-') {
            return a
                .trim()
                .parse::<u16>()
                .ok()
                .zip(b.trim().parse::<u16>().ok())
                .map(|(a, b)| (a..=b).contains(&code))
                .unwrap_or(false);
        }
        part.parse::<u16>().ok() == Some(code)
    })
}

fn json_at<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = root;
    for part in path.split('.') {
        let (key, index) = if let Some((key, raw)) = part.split_once('[') {
            (key, raw.strip_suffix(']')?.parse::<usize>().ok())
        } else {
            (part, None)
        };
        if !key.is_empty() {
            current = current.get(key)?;
        }
        if let Some(index) = index {
            current = current.get(index)?;
        }
    }
    Some(current)
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
fn down(message: &str) -> Outcome {
    Outcome {
        status: 0,
        status_code: 0,
        message: message.into(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn commands_are_polled_and_executed_when_probes_are_disabled() {
        use crate::direct::tests::{read_request, respond};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = crate::config::test_config();
        cfg.endpoint = format!("http://{}", listener.local_addr().unwrap());
        cfg.allow_probes = false;
        cfg.allow_commands = true;
        let (signals, mut received) = mpsc::channel(4);
        let runner = tokio::spawn(run_control(cfg, signals));
        let server = tokio::spawn(async move {
            let mut acknowledged = false;
            while !acknowledged {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (path, body) = read_request(&mut socket).await;
                let response = if path.contains("/config/") {
                    serde_json::json!({"runtime_config":null})
                } else if path.contains("/jobs/") {
                    serde_json::json!({"jobs":[], "commands":[{"id":"command","action":"re_report","lease_token":"lease"}]})
                } else {
                    assert!(path.contains("/commands/") && path.contains("/result"), "{path}");
                    assert!(body.to_string().contains("command"));
                    acknowledged = true;
                    serde_json::json!({"ok":true})
                };
                respond(&mut socket, 200, response).await;
            }
        });
        assert!(matches!(tokio::time::timeout(Duration::from_secs(5), received.recv()).await.unwrap(), Some(Signal::ReReport)));
        tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
        runner.abort();
        assert!(runner.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn legacy_long_probe_is_cancelled_on_config_change_and_task_shutdown() {
        use crate::direct::tests::{read_request, respond};
        for reconfigure in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut cfg = crate::config::test_config();
            cfg.endpoint = format!("http://{}", listener.local_addr().unwrap());
            cfg.allow_commands = false;
            let state = crate::runtime_config::SyncState::new(&cfg);
            let shared = state.direct.clone();
            let address = target.local_addr().unwrap().to_string();
            let server = tokio::spawn(async move {
                let mut configs = 0;
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let (path, _) = read_request(&mut socket).await;
                    if path.contains("/config/") {
                        configs += 1;
                        let response = if configs == 1 { serde_json::json!({"runtime_config":null}) }
                            else { serde_json::json!({"runtime_config":null,"monitor_targets_version":"changed","monitor_targets":[]}) };
                        respond(&mut socket, 200, response).await;
                    } else {
                        assert!(path.contains("/jobs/"), "{path}");
                        respond(&mut socket, 200, serde_json::json!({"jobs":[{
                            "addons":{}, "run_id":"run", "monitor_id":"monitor", "target":address,
                            "type":"tcp", "method":"GET", "options":{"expect":"never"},
                            "expected_status":"200-299", "keyword":null,"timeout_ms":3600000,
                            "lease_expires_at":u64::MAX,"lease_token":"lease"
                        }]})).await;
                    }
                }
            });
            let (signals, _received) = mpsc::channel(4);
            let runner = tokio::spawn(run_control_with_state(cfg, signals, state));
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), target.accept()).await.unwrap().unwrap();
            if reconfigure { shared.resync.notify_one(); } else { runner.abort(); }
            let mut byte = [0];
            assert_eq!(tokio::time::timeout(Duration::from_secs(3), socket.read(&mut byte)).await.unwrap().unwrap(), 0);
            runner.abort();
            assert!(runner.await.unwrap_err().is_cancelled());
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
        }
    }

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn disabled_commands_do_not_emit_receipts_or_signals() {
        let mut cfg = crate::config::test_config();
        cfg.allow_commands = false;
        let (results, mut result_rx) = mpsc::channel(4);
        let (signals, mut signal_rx) = mpsc::channel(4);
        let bytes = br#"{"commands":[{"id":"1","lease_token":"lease","action":"re_report"},{"id":"2","lease_token":"lease","action":"upgrade"}]}"#;
        assert_eq!(
            handle_commands(bytes, &results, &signals, &cfg).await,
            (0, false)
        );
        for action in [
            Action::ReReport,
            Action::Restart,
            Action::Upgrade,
            Action::CheckUpdate,
        ] {
            let command = Command {
                id: "1".into(),
                lease_token: "lease".into(),
                action,
            };
            assert!(!run_command(&command, &results, &signals, &cfg).await);
        }
        assert!(result_rx.try_recv().is_err() && signal_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn disabled_probes_and_commands_only_poll_configuration() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = crate::config::test_config();
        cfg.endpoint = format!("http://{}", listener.local_addr().unwrap());
        cfg.allow_probes = false;
        cfg.allow_commands = false;
        let (signals, _signal_rx) = mpsc::channel(1);
        let running = tokio::spawn(run(cfg, signals));
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut bytes = vec![0; 8192];
        let length = stream.read(&mut bytes).await.unwrap();
        let request = String::from_utf8_lossy(&bytes[..length]);
        assert!(
            request.starts_with("POST /api/public/agent/config/fixture "),
            "{request}"
        );
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 23\r\nConnection: close\r\n\r\n{\"runtime_config\":null}").await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        running.abort();
    }

    #[tokio::test]
    async fn negotiated_direct_mode_stops_probe_only_jobs_but_keeps_commands() {
        use crate::direct::tests::{read_request, respond};
        for (direct, commands) in [(false, false), (true, false), (true, true)] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut cfg = crate::config::test_config();
            cfg.endpoint = format!("http://{}", listener.local_addr().unwrap());
            cfg.allow_commands = commands;
            let (signals, mut rx) = mpsc::channel(4);
            let running = tokio::spawn(run(cfg, signals));
            let (mut socket, _) = listener.accept().await.unwrap();
            let (path, _) = read_request(&mut socket).await;
            assert!(path.starts_with("POST /api/public/agent/config/"));
            respond(&mut socket,200,if direct {
                serde_json::json!({"runtime_config":null,"latency_targets_version":"l","latency_targets":[],"monitor_targets_version":"m","monitor_targets":[]})
            } else {serde_json::json!({"runtime_config":null})}).await;
            if direct && !commands {
                assert!(
                    tokio::time::timeout(Duration::from_millis(100), listener.accept())
                        .await
                        .is_err()
                );
            } else {
                let (mut socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let (path, _) = read_request(&mut socket).await;
                assert!(path.starts_with("GET /api/public/agent/jobs/"));
                respond(&mut socket,200,serde_json::json!({"jobs":[],"commands":if commands {serde_json::json!([{"id":"c","action":"re_report","lease_token":"lease"}])} else {serde_json::json!([])}})).await;
                if commands {
                    assert!(matches!(
                        tokio::time::timeout(Duration::from_secs(2), rx.recv())
                            .await
                            .unwrap(),
                        Some(Signal::ReReport)
                    ));
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let (path, body) = read_request(&mut socket).await;
                    assert!(path.starts_with("POST /api/public/agent/commands/fixture/result"));
                    assert_eq!(body["id"], "c");
                    assert_eq!(body["ok"], true);
                    respond(&mut socket, 200, serde_json::json!({"ok":true})).await;
                }
            }
            running.abort();
            let _ = running.await;
        }
    }

    #[tokio::test]
    async fn stale_monitor_wakes_configuration_exchange_immediately_without_cached_version() {
        use crate::direct::tests::{monitor_target, read_request, respond};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = crate::config::test_config();
        cfg.endpoint = format!("http://{}", listener.local_addr().unwrap());
        cfg.allow_commands = false;
        let (signals, mut rx) = mpsc::channel(4);
        let running = tokio::spawn(run(cfg, signals));
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        let mut target = monitor_target();
        target.kind = "dns".into();
        target.target = "localhost".into();
        target.interval_sec = 1;
        respond(&mut socket,200,serde_json::json!({"runtime_config":null,"monitor_targets_version":"old","monitor_targets":[target]})).await;
        let Some(Signal::DirectReport(report)) =
            tokio::time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .unwrap()
        else {
            panic!("expected monitor report")
        };
        assert_eq!(
            report.batch(true).unwrap().kind,
            crate::direct::Kind::Monitor
        );
        report.complete(Err(crate::direct::MonitorTargetStale.into()));
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let (path, body) = read_request(&mut socket).await;
        assert!(path.starts_with("POST /api/public/agent/config/"));
        assert!(body.get("monitor_targets_version").is_none());
        respond(&mut socket,200,serde_json::json!({"runtime_config":null,"monitor_targets_version":"new","monitor_targets":[]})).await;
        running.abort();
        let _ = running.await;
    }

    #[test]
    fn active_polls_keep_the_base_interval() {
        let mut backoff = IdleBackoff::default();
        for _ in 0..4 {
            assert_eq!(backoff.next_interval(true), POLL_INTERVAL);
            assert_eq!(backoff.consecutive_idle, 0);
        }
    }

    #[test]
    fn idle_polls_back_off_only_after_the_first_empty_poll() {
        let mut backoff = IdleBackoff::default();
        for interval in [
            POLL_INTERVAL,
            IDLE_POLL_INTERVAL,
            MAX_IDLE_POLL_INTERVAL,
            MAX_IDLE_POLL_INTERVAL,
            MAX_IDLE_POLL_INTERVAL,
        ] {
            assert_eq!(backoff.next_interval(false), interval);
        }
        assert_eq!(backoff.consecutive_idle, 3);
    }

    #[test]
    fn jobs_commands_and_config_changes_reset_idle_polling() {
        for (has_jobs, has_commands, config_changed) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let mut backoff = IdleBackoff::default();
            for _ in 0..3 {
                backoff.next_interval(false);
            }
            let active = has_jobs || has_commands || config_changed;
            assert_eq!(backoff.next_interval(active), POLL_INTERVAL);
            assert_eq!(backoff.consecutive_idle, 0);
            assert_eq!(backoff.next_interval(false), POLL_INTERVAL);
            assert_eq!(backoff.next_interval(false), IDLE_POLL_INTERVAL);
        }
    }

    #[test]
    fn config_sync_starts_immediately_then_settles_at_the_idle_interval() {
        let now = TokioInstant::now();
        let mut schedule = ConfigSyncSchedule::new(now);
        assert_eq!(schedule.next_config_sync, now);
        schedule.success(now, false);
        assert_eq!(schedule.next_config_sync, now + CONFIG_SYNC_ACTIVE_INTERVAL);
        for _ in 0..3 {
            let now = schedule.next_config_sync;
            schedule.success(now, false);
            assert_eq!(schedule.next_config_sync, now + CONFIG_SYNC_IDLE_INTERVAL);
        }
    }

    #[test]
    fn config_changes_restore_the_active_sync_interval() {
        let now = TokioInstant::now();
        let mut schedule = ConfigSyncSchedule::new(now);
        schedule.success(now, false);
        schedule.success(schedule.next_config_sync, false);
        for _ in 0..2 {
            let now = schedule.next_config_sync;
            schedule.success(now, true);
            assert_eq!(schedule.next_config_sync, now + CONFIG_SYNC_ACTIVE_INTERVAL);
        }
        let now = schedule.next_config_sync;
        schedule.success(now, false);
        assert_eq!(schedule.next_config_sync, now + CONFIG_SYNC_IDLE_INTERVAL);
    }

    #[test]
    fn config_retry_preserves_its_deadline_then_restores_the_active_interval() {
        let now = TokioInstant::now();
        let mut schedule = ConfigSyncSchedule::new(now);
        schedule.success(now, false);
        schedule.success(schedule.next_config_sync, false);
        let retry_at = schedule.next_config_sync + Duration::from_secs(300);
        schedule.fail(retry_at);
        assert_eq!(schedule.next_config_sync, retry_at);
        schedule.success(retry_at, false);
        assert_eq!(schedule.next_config_sync, retry_at + CONFIG_SYNC_ACTIVE_INTERVAL);
        let now = schedule.next_config_sync;
        schedule.success(now, false);
        assert_eq!(schedule.next_config_sync, now + CONFIG_SYNC_IDLE_INTERVAL);
    }

    async fn fixture(response: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let _ = stream.read(&mut request).await;
            let _ = stream.write_all(response).await;
        });
        format!("http://fixture.example.com:{}", address.port())
    }

    async fn idle_fixture(delay: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(delay).await;
        });
        format!("http://fixture.example.com:{}", address.port())
    }

    async fn read_request(stream: &mut TcpStream) -> Value {
        let mut bytes = Vec::new();
        let mut chunk = [0; 1024];
        loop {
            let count = stream.read(&mut chunk).await.unwrap();
            assert_ne!(count, 0, "fixture request ended early");
            bytes.extend_from_slice(&chunk[..count]);
            let Some(split) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
                continue;
            };
            let headers = String::from_utf8_lossy(&bytes[..split]);
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if bytes.len() >= split + 4 + length {
                return serde_json::from_slice(&bytes[split + 4..split + 4 + length]).unwrap();
            }
        }
    }

    async fn respond(stream: &mut TcpStream, status: u16, body: &str) {
        let label = if status == 200 {
            "OK"
        } else if status == 404 {
            "Not Found"
        } else if status == 409 {
            "Conflict"
        } else {
            "Service Unavailable"
        };
        let response = format!(
            "HTTP/1.1 {status} {label}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }

    fn result(run_id: &str) -> ResultBody {
        ResultBody {
            steps: None,
            days_left: None,
            records: None,
            addons: AddonResults::default(),
            run_id: run_id.into(),
            lease_token: "lease".into(),
            observed_at: 1,
            status: 1,
            status_code: 200,
            latency_ms: 1,
            message: String::new(),
        }
    }

    fn job(target: String) -> Job {
        Job {
            addons: AddonRequest::default(),
            run_id: "run".into(),
            monitor_id: "monitor".into(),
            probe: Probe {
                target,
                kind: "http".into(),
                method: "GET".into(),
                options: Value::Null,
                expected_status: "200-299".into(),
                keyword: None,
                timeout_ms: 500,
                warn_days: 0,
            },
            lease_expires_at: u64::MAX,
            lease_token: "lease".into(),
        }
    }

    #[tokio::test]
    async fn slow_addons_do_not_inflate_primary_latency() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let resolver = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let resolver_url = format!("http://{}/dns-query", resolver.local_addr().unwrap());
        let responder = tokio::spawn(async move {
            let (mut stream, _) = resolver.accept().await.unwrap();
            let mut buffer = [0; 4096];
            stream.read(&mut buffer).await.unwrap();
            tokio::time::sleep(Duration::from_millis(600)).await;
            let body = r#"{"Status":0,"Answer":[{"type":1,"data":"192.0.2.1"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let target =
            fixture(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
        let mut task = job(target);
        task.timeout_ms = 2000;
        task.options = serde_json::json!({"maxLatencyMs":400});
        task.addons.dns = Some(crate::probe_addons::DnsRequest {
            hostname: "example.com".into(),
            record_type: "A".into(),
            resolver: resolver_url,
            expected: "192.0.2.1".into(),
        });
        let client = fixture_http_client();
        let start = Instant::now();
        let result = execute(&client, task).await.unwrap();
        assert!(start.elapsed() >= Duration::from_millis(600));
        assert!(
            result.latency_ms < 400,
            "primary latency: {}",
            result.latency_ms
        );
        assert_eq!(result.status, 1);
        assert_eq!(result.addons.dns.unwrap().status, 1);
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn http_fixtures_check_success_status_keyword_and_body_cap() {
        let client = fixture_http_client();
        let target =
            fixture(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nready")
                .await;
        let mut healthy = job(target);
        healthy.keyword = Some("ready".into());
        assert_eq!(run_target(&client, &healthy).await.status, 1);

        let target =
            fixture(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        assert_eq!(run_target(&client, &job(target)).await.status, 0);

        let body = "x".repeat(MAX_BODY + 1);
        let response: &'static [u8] = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .into_bytes()
            .into_boxed_slice(),
        );
        let target = fixture(response).await;
        let mut bounded = job(target);
        bounded.keyword = Some("absent".into());
        assert_eq!(run_target(&client, &bounded).await.status, 0);
    }

    #[tokio::test]
    async fn slow_success_is_reported_as_warning() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 2048];
            socket.read(&mut request).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        });
        let mut slow = job(format!("http://fixture.example.com:{}", address.port()));
        slow.options = serde_json::json!({"maxLatencyMs": 1});
        let result = execute(&fixture_http_client(), slow).await.unwrap();
        assert_eq!(result.status, 2);
        assert_eq!(result.status_code, 200);
    }

    #[tokio::test]
    async fn target_deadline_bounds_a_stalled_http_request() {
        let target = idle_fixture(Duration::from_millis(500)).await;
        let mut stalled = job(target);
        stalled.timeout_ms = 50;
        let result = execute(&fixture_http_client(), stalled).await.unwrap();
        assert_eq!(result.status, 0);
        assert!(result.latency_ms < 300);
    }

    #[tokio::test]
    async fn rejected_result_stays_queued_until_a_valid_duplicate_ack() {
        let client = reqwest::Client::new();
        let mut pending = VecDeque::from([ResultBody {
            steps: None,
            days_left: None,
            records: None,
            addons: AddonResults::default(),
            run_id: "run".into(),
            lease_token: "lease".into(),
            observed_at: 1,
            status: 1,
            status_code: 200,
            latency_ms: 1,
            message: String::new(),
        }]);
        let rejected = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rejected_url = Url::parse(&format!(
            "http://{}/results/token",
            rejected.local_addr().unwrap()
        ))
        .unwrap();
        let rejected_server = tokio::spawn(async move {
            let (mut stream, _) = rejected.accept().await.unwrap();
            let mut request = vec![0; 2048];
            let _ = stream.read(&mut request).await;
            stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        });
        assert!(upload_pending(&client, &rejected_url, &mut pending)
            .await
            .is_err());
        rejected_server.await.unwrap();
        assert_eq!(pending.len(), 1);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/results/token",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let ack_server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 2048];
            let _ = stream.read(&mut request).await;
            let body = r#"{"ok":true,"duplicate":true}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        upload_pending(&client, &url, &mut pending).await.unwrap();
        ack_server.await.unwrap();
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn stale_and_missing_leases_are_dropped_before_the_next_valid_result() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/results/token",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let server = tokio::spawn(async move {
            let responses = [
                (409, r#"{"error":"stale"}"#),
                (404, r#"{"error":"not_found"}"#),
                (200, r#"{"ok":true,"duplicate":false}"#),
            ];
            let mut received = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                received.push(
                    read_request(&mut stream).await["run_id"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                );
                respond(&mut stream, status, body).await;
            }
            received
        });
        let client = reqwest::Client::new();
        let mut pending = VecDeque::from([result("expired"), result("deleted"), result("valid")]);
        upload_pending(&client, &url, &mut pending).await.unwrap();
        assert!(pending.is_empty());
        assert_eq!(server.await.unwrap(), ["expired", "deleted", "valid"]);
    }

    #[tokio::test]
    async fn a_fast_result_uploads_while_its_slow_batch_peer_is_running() {
        use futures_util::FutureExt;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let slow_finished = Arc::new(AtomicBool::new(false));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/results/token",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let slow_seen_by_first_upload = slow_finished.clone();
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let mut first_tx = Some(first_tx);
            for index in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_request(&mut stream).await;
                if index == 0 {
                    let run_id = request["run_id"].as_str().unwrap().to_owned();
                    let slow_done = slow_seen_by_first_upload.load(Ordering::SeqCst);
                    let _ = first_tx.take().unwrap().send((run_id, slow_done));
                }
                respond(&mut stream, 200, r#"{"ok":true,"duplicate":false}"#).await;
            }
        });

        let client = reqwest::Client::new();
        let (sender, receiver) = mpsc::channel(MAX_QUEUE);
        let uploader = tokio::spawn(upload_loop(client, url, receiver));
        let slow_done = slow_finished.clone();
        let mut completed = stream::iter(vec![
            async move {
                tokio::time::sleep(Duration::from_millis(250)).await;
                slow_done.store(true, Ordering::SeqCst);
                Some(result("slow"))
            }
            .boxed(),
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Some(result("fast"))
            }
            .boxed(),
        ])
        .buffer_unordered(2);
        forward_completed(&mut completed, &sender).await;
        drop(sender);

        assert_eq!(first_rx.await.unwrap(), ("fast".into(), false));
        server.await.unwrap();
        uploader.await.unwrap();
    }

    #[tokio::test]
    async fn tcp_fixture_checks_banner_and_connection_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"SSH-2.0-fixture\r\n").await.unwrap();
        });
        let mut probe = job(format!("{address}"));
        probe.kind = "tcp".into();
        probe.options = serde_json::json!({"expect":"SSH-2.0"});
        assert_eq!(run_tcp(&probe).await.status, 1);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        probe.target = address.to_string();
        assert_eq!(run_tcp(&probe).await.status, 0);
    }

    #[test]
    fn rejects_malformed_jobs_and_accepts_ipv6_target_shape() {
        let mut item = job("https://example.test/".into());
        assert!(valid_job(&item));
        item.target = "file:///etc/passwd".into();
        assert!(!valid_job(&item));
        item.kind = "tcp".into();
        item.target = "[::1]:443".into();
        assert!(valid_job(&item));
        item.timeout_ms = 0;
        assert!(!valid_job(&item));
    }

    #[test]
    fn result_ack_requires_json_success_and_allows_duplicate_replay() {
        assert!(parse_result_ack(br#"{"ok":true,"duplicate":false}"#).is_ok());
        assert!(parse_result_ack(br#"{"ok":true,"duplicate":true}"#).is_ok());
        assert!(parse_result_ack(b"<html>200</html>").is_err());
        assert!(parse_result_ack(br#"{"ok":false,"duplicate":false}"#).is_err());
    }

    #[test]
    fn only_backend_confirmed_missing_leases_are_terminal() {
        assert!(invalidated_lease(409, br#"{"error":"stale"}"#));
        assert!(invalidated_lease(404, br#"{"error":"not_found"}"#));
        assert!(!invalidated_lease(409, br#"{"error":"conflict"}"#));
        assert!(!invalidated_lease(400, br#"{"error":"invalid"}"#));
        assert!(!invalidated_lease(401, br#"{"error":"invalid token"}"#));
        assert!(!invalidated_lease(503, br#"{"error":"stale"}"#));
        assert!(!invalidated_lease(409, b"<html>stale</html>"));
    }

    #[test]
    fn job_poll_rejects_html_success_and_caps_invalid_job_batches() {
        assert!(decode_jobs(b"<html>200</html>").is_err());
        let encoded = serde_json::json!({
            "run_id":"run", "monitor_id":"monitor", "target":"http://127.0.0.1/", "addons":{},
            "type":"http", "method":"GET", "options":{}, "expected_status":"200-299",
            "keyword":null, "timeout_ms":500, "lease_expires_at":u64::MAX, "lease_token":"lease"
        });
        let response = serde_json::json!({ "jobs": (0..MAX_JOBS + 2).map(|_| encoded.clone()).collect::<Vec<_>>() });
        assert_eq!(
            decode_jobs(&serde_json::to_vec(&response).unwrap())
                .unwrap()
                .len(),
            MAX_JOBS
        );
    }

    #[test]
    fn job_routes_keep_an_encoded_endpoint_token() {
        let cfg = Config {
            endpoint: "https://host.test/api/public/agent/a%2Fb".into(),
            token: "ignored".into(),
            sample_interval_secs: 5,
            report_interval_secs: 60,
            report_interval_explicit: false,
            insecure: false,
            include_nics: vec![],
            exclude_nics: vec![],
            include_mounts: vec![],
            exclude_mounts: vec![],
            auto_update: false,
            log_file: None,
            service_tier: None,

            config_path: std::path::PathBuf::from("unused"),
            runtime_overrides: Default::default(),
            collect_public_ip: true, collect_geo: true, collect_system_meta: true, collect_interfaces: true, collect_mounts: true, collect_processes: true, allow_probes: true, allow_commands: true,
            collect_gpus: false,
            collect_sensors: false,
            collect_containers: false,
            container_socket: None,
        };
        let (jobs, results, commands) = job_urls(&cfg).unwrap();
        assert_eq!(jobs.path(), "/api/public/agent/jobs/a%2Fb");
        assert_eq!(results.path(), "/api/public/agent/results/a%2Fb");
        assert_eq!(commands.path(), "/api/public/agent/commands/a%2Fb/result");
    }

    #[test]
    fn command_ack_requires_json_success() {
        assert!(parse_command_ack(br#"{"ok":true}"#).is_ok());
        assert!(parse_command_ack(br#"{"ok":false}"#).is_err());
        assert!(parse_command_ack(b"<html>200</html>").is_err());
    }

    #[test]
    fn an_unsupervised_agent_refuses_to_end_itself() {
        let command = Command {
            id: "id".into(),
            action: Action::Restart,
            lease_token: "lease".into(),
        };
        let refused = refuse(&command);
        assert!(!refused.ok);
        assert_eq!(refused.id, "id");
        assert!(refused.message.contains("unsupervised") || refused.message.contains("supervises"));

        let accepted = ack(&command, "fine");
        assert!(accepted.ok);
        assert_eq!(accepted.lease_token, "lease");
    }

    #[test]
    fn command_results_send_back_the_lease_they_were_issued_under() {
        let pending = PendingCommand::report(CommandResultBody {
            id: "command-id".into(),
            lease_token: "lease-token".into(),
            ok: true,
            message: "done".into(),
        });
        assert_eq!(
            serde_json::to_value(&pending).unwrap(),
            serde_json::json!({
                "id": "command-id",
                "lease_token": "lease-token",
                "ok": true,
                "message": "done",
            })
        );
    }
    #[tokio::test]
    async fn probe_http_tls_checks_certificate_chain_and_hostname() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for (trusted, correct_name) in [(true, true), (false, true), (true, false)] {
            let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            let bytes = certificate.serialize_der().unwrap();
            let der = rustls::pki_types::CertificateDer::from(bytes.clone());
            let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
                certificate.serialize_private_key_der(),
            );
            let config = rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![der], key.into())
                .unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                if let Ok(mut tls) = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config))
                    .accept(socket)
                    .await
                {
                    let mut request = [0; 4096];
                    let _ = tls.read(&mut request).await;
                    let _ = tls
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                }
            });
            let mut builder = target_client_builder().resolve("localhost", "127.0.0.1:0".parse().unwrap());
            if trusted {
                builder =
                    builder.add_root_certificate(reqwest::Certificate::from_der(&bytes).unwrap());
            }
            let client = builder.build().unwrap();
            let host = if correct_name {
                "localhost"
            } else {
                "127.0.0.1"
            };
            let result = client.get(format!("https://{host}:{port}/")).send().await;
            if trusted && correct_name {
                assert_eq!(result.unwrap().text().await.unwrap(), "ok");
            } else {
                assert!(result.is_err(), "invalid certificate unexpectedly accepted");
            }
            server.await.unwrap();
        }
    }
}

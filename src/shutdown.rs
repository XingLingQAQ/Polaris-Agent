//! Shutdown signalling.
//!
//! A container stop sends SIGTERM to PID 1, waits ten seconds, then SIGKILLs.
//! Without a handler the probe dies at the SIGKILL and never gets to say
//! anything - which is invisible on a normal run and very confusing when the
//! operator is trying to work out whether it exited or was killed.
//!
//! SIGTERM and SIGINT both set a flag. `wait()` lets a task park on it, so a
//! long report loop can stop promptly instead of finishing its current tick.
//!
//! Windows has no SIGTERM worth handling - the service manager stops the
//! process outright - so there `wait()` parks forever and the loop only ends
//! by being killed, which is what the platform does anyway.
//!
//! 停止信号处理：容器停止时先向 PID 1 发送 SIGTERM，等待十秒后发送 SIGKILL。
//! 没有处理器时，探针会被 SIGKILL 终止而无法说明情况；平时不明显，排查退出原因时容易困惑。
//! SIGTERM 和 SIGINT 都设置停止标志；`wait()` 让任务等待该标志，使长上报循环及时停止，
//! 不必等待当前周期结束。Windows 服务管理器会直接终止进程，没有值得处理的 SIGTERM，
//! 因此该平台的 `wait()` 一直等待，循环只会在进程被终止时结束，与平台行为一致。

use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

struct Shutdown {
    requested: AtomicBool,
    notify: Notify,
}

impl Shutdown {
    const fn new() -> Self {
        Self { requested: AtomicBool::new(false), notify: Notify::const_new() }
    }

    fn requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    async fn wait(&self) {
        let notified = self.notify.notified();
        if !self.requested() {
            notified.await;
        }
    }

    fn trigger(&self) {
        if !self.requested.swap(true, Ordering::SeqCst) {
            self.notify.notify_waiters();
        }
    }
}

static SHUTDOWN: Shutdown = Shutdown::new();

/// Has a shutdown been asked for?
/// 是否已请求停止？
pub fn requested() -> bool {
    SHUTDOWN.requested()
}

/// Resolve when a shutdown is requested. Safe to call repeatedly; every caller
/// wakes on the same signal.
/// 请求停止时返回；可重复调用，所有调用者都会被同一信号唤醒。
pub async fn wait() {
    SHUTDOWN.wait().await;
}

/// Flag a shutdown and wake everyone waiting. Called from the signal handler.
/// 标记停止并唤醒所有等待者；由信号处理器调用。
fn trigger() {
    SHUTDOWN.trigger();
}

/// Install the handlers. Call once, early.
///
/// Failure is not fatal: on a platform without these signals the probe simply
/// runs until it is killed, which is what would have happened regardless.
/// 尽早安装一次处理器；失败不致命，不支持这些信号的平台本来也会运行至被终止。
pub fn install() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        for (kind, name) in [
            (SignalKind::terminate(), "SIGTERM"),
            (SignalKind::interrupt(), "SIGINT"),
            (SignalKind::hangup(), "SIGHUP"),
        ] {
            match signal(kind) {
                Ok(mut stream) => {
                    tokio::spawn(async move {
                        if stream.recv().await.is_some() {
                            tracing::info!("{name} received - shutting down");
                            trigger();
                        }
                    });
                }
                Err(e) => {
                    tracing::debug!("cannot listen for {name}: {e}");
                }
            }
        }
    }

    #[cfg(not(unix))]
    {
        // Ctrl-C is still worth catching, even where the service manager does
        // not use signals: an operator running it by hand in a terminal
        // expects it to stop.
        // 即使服务管理器不使用信号，也要捕获手动运行时的 Ctrl-C。
        tokio::spawn(async {
            if tokio::signal::ctrl_c().await.is_ok() {
                tracing::info!("interrupt received - shutting down");
                trigger();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_unrequested() {
        assert!(!Shutdown::new().requested());
    }

    #[tokio::test]
    async fn private_shutdown_wakes_all_waiters_without_affecting_other_instances() {
        let shutdown = Shutdown::new();
        let other = Shutdown::new();
        let first = shutdown.wait();
        let second = shutdown.wait();
        tokio::pin!(first, second);
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut second).is_pending());
        shutdown.trigger();
        shutdown.trigger();
        tokio::time::timeout(std::time::Duration::from_millis(100), async {
            tokio::join!(first, second);
        }).await.unwrap();
        assert!(shutdown.requested());
        assert!(!other.requested());
    }

    #[tokio::test]
    async fn wait_returns_when_already_requested() {
        let shutdown = Shutdown::new();
        shutdown.trigger();
        tokio::time::timeout(std::time::Duration::from_millis(100), shutdown.wait())
            .await
            .expect("wait() should return immediately once shutdown is requested");
    }
}

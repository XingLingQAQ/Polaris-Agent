use anyhow::Result;

#[cfg(not(windows))]
pub async fn prepare(_cfg: &crate::config::Config) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
struct PendingRestart {
    helper: Option<tokio::process::Child>,
    script: std::path::PathBuf,
    ready: std::path::PathBuf,
}

#[cfg(windows)]
impl Drop for PendingRestart {
    fn drop(&mut self) {
        if let Some(helper) = &mut self.helper {
            if let Err(error) = helper.start_kill() {
                tracing::warn!(%error, "cannot terminate cancelled restart helper");
            }
            for path in [&self.script, &self.ready] {
                if let Err(error) = std::fs::remove_file(path) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        tracing::warn!(%error, "cannot remove cancelled restart handoff");
                    }
                }
            }
        }
    }
}

#[cfg(all(windows, test))]
mod tests {
    #[tokio::test]
    async fn cancelled_restart_terminates_the_helper_and_removes_handoff_files() {
        let root =
            std::env::temp_dir().join(format!("polaris-cancel-restart-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let script = root.join("restart.ps1");
        let ready = root.join("restart.ready");
        std::fs::write(&script, b"fixture").unwrap();
        std::fs::write(&ready, b"fixture").unwrap();
        let child = tokio::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 60",
            ])
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        drop(super::PendingRestart {
            helper: Some(child),
            script: script.clone(),
            ready: ready.clone(),
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut system = sysinfo::System::new();
            while system.refresh_process(sysinfo::Pid::from_u32(pid)) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(!script.exists() && !ready.exists());
        std::fs::remove_dir(root).unwrap();
    }
}

#[cfg(windows)]
pub async fn prepare(cfg: &crate::config::Config) -> Result<()> {
    use anyhow::{bail, Context};
    use std::{fs, process::Stdio, time::Duration};

    let installation = crate::management::load(&cfg.config_path)?;
    anyhow::ensure!(
        installation.manager == "windows-task",
        "restart requires an installed scheduled task"
    );
    let executable = std::env::current_exe()?.canonicalize()?;
    anyhow::ensure!(
        executable == installation.executable.canonicalize()?,
        "the running Agent does not match its installation"
    );
    let directory = executable.parent().context("executable has no directory")?;
    let script = directory.join(format!(".polaris-restart-{}.ps1", std::process::id()));
    let ready = directory.join(format!(".polaris-restart-{}.ready", std::process::id()));
    anyhow::ensure!(
        !script.exists() && !ready.exists(),
        "a restart handoff is already present"
    );
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(executable.with_extension("restart.log"))?;
    crate::storage::write_private(&script, include_bytes!("updater/windows-restart.ps1"))?;
    let helper = tokio::process::Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script)
        .arg("-AgentProcessId")
        .arg(std::process::id().to_string())
        .arg("-Executable")
        .arg(&executable)
        .arg("-TaskName")
        .arg(&installation.service_name)
        .arg("-ReadyFile")
        .arg(&ready)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .creation_flags(0x0100_0000 | 0x0800_0000 | 0x0000_0200)
        .spawn()
        .context("cannot start the Windows restart helper");
    let helper = match helper {
        Ok(helper) => helper,
        Err(error) => {
            fs::remove_file(script).context("cannot remove failed restart script")?;
            return Err(error);
        }
    };
    let mut handoff = PendingRestart {
        helper: Some(helper),
        script,
        ready,
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if matches!(
            tokio::fs::read_to_string(&handoff.ready).await.as_deref(),
            Ok("ready")
        ) {
            handoff.helper.take();
            return Ok(());
        }
        if let Some(status) = handoff.helper.as_mut().unwrap().try_wait()? {
            bail!("Windows restart helper failed: {status}");
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("Windows restart helper did not become ready");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

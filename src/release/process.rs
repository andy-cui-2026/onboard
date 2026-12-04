// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::{
    io::{Read, Seek},
    os::unix::process::CommandExt,
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use rustix::{
    io::Errno,
    process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid},
};

pub(super) const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub(super) struct ProbeTimeout(Duration);

impl std::fmt::Display for ProbeTimeout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "command exceeded {:?}", self.0)
    }
}

impl std::error::Error for ProbeTimeout {}

pub(super) fn probe_output(command: &mut Command, timeout: Duration) -> Result<Output> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .context("provider probe timeout is out of range")?;
    probe_output_until(command, deadline)
}

pub(super) fn probe_output_until(command: &mut Command, deadline: Instant) -> Result<Output> {
    let timeout = deadline.saturating_duration_since(Instant::now());
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    // A descendant may inherit these descriptors. Files let us collect the report
    // without waiting for every writer to close a pipe.
    command
        .process_group(0)
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?);
    if Instant::now() >= deadline {
        return Err(ProbeTimeout(timeout).into());
    }
    let mut child = command.spawn()?;
    let pid = Pid::from_child(&child);
    let completed = loop {
        // Keep the leader unreaped until the group is terminated so its ID
        // cannot be recycled while it is still used for signaling.
        match waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
        ) {
            Ok(Some(_)) => break Ok(true),
            Ok(None) | Err(Errno::INTR) => {}
            Err(error) => break Err(error),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break Ok(false);
        }
        thread::sleep(remaining.min(Duration::from_millis(20)));
    };
    let stopped = match kill_process_group(pid, Signal::KILL) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(error) => Err(error),
    };
    let status = child.wait();
    stopped.context("stop provider probe process group")?;
    let status = status.context("reap provider probe")?;
    if !completed.context("wait for provider probe")? {
        return Err(ProbeTimeout(timeout).into());
    }
    stdout.rewind()?;
    stderr.rewind()?;
    let mut output = Output {
        status,
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    stdout.read_to_end(&mut output.stdout)?;
    stderr.read_to_end(&mut output.stderr)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_expired_probe_cannot_start_a_process() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut command = Command::new("/bin/sh");
        command
            .current_dir(directory.path())
            .args(["-c", "touch started"]);
        let error = probe_output(&mut command, Duration::ZERO).unwrap_err();
        assert!(error.is::<ProbeTimeout>());
        assert!(!directory.path().join("started").exists());
        Ok(())
    }

    #[test]
    fn probe_timeout_terminates_the_process_group() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let marker = directory.path().join("completed");
        let started = directory.path().join("started");
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "(printf started > started; /bin/sleep 1; printf escaped > completed) & wait",
            ])
            .current_dir(directory.path());
        let error = probe_output(&mut command, Duration::from_millis(400))
            .expect_err("a provider that exceeds its budget must be stopped");
        assert!(error.is::<ProbeTimeout>(), "{error:#}");
        assert!(started.is_file());
        thread::sleep(Duration::from_secs(1));
        assert!(!marker.exists(), "the background writer survived its probe");
        Ok(())
    }
}

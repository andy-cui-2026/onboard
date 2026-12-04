// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use rustix::net::sockopt::socket_peercred;

use super::*;

pub(super) struct Peripherals {
    listeners: BTreeMap<String, PathBuf>,
    pub(super) recorder: Option<recorder::Recorder>,
}

impl Peripherals {
    pub(super) fn read(root: &Path, inputs: &InstallInputs, services: &Services) -> Result<Self> {
        let mut listeners = BTreeMap::new();
        let mut sockets = BTreeSet::new();
        let recorder = services
            .recorder()
            .map(|service| recorder::Recorder::read(inputs, services, service))
            .transpose()?;
        for service in &services.peripherals {
            let socket = match service.role {
                ServiceRole::Gimbal => continue,
                ServiceRole::Attitude => PathBuf::from(
                    crate::profile::AttitudeSource::from_fleet(&inputs.providers[CONTROL])?.socket,
                ),
                ServiceRole::Media | ServiceRole::S2 | ServiceRole::RealtimeRelay => {
                    qualification::release_listener(root, inputs, &service.artifact)?
                }
                ServiceRole::Recorder => recorder
                    .as_ref()
                    .context("missing managed Recorder configuration")?
                    .socket()
                    .to_owned(),
                _ => unreachable!("only peripheral services are qualified here"),
            };
            ensure!(
                sockets.insert(socket.clone()),
                "managed provider {:?} shares a listener with another provider",
                service.artifact
            );
            listeners.insert(service.artifact.clone(), socket);
        }
        Ok(Self {
            listeners,
            recorder,
        })
    }

    pub(super) fn confirm(
        &self,
        target: &Target,
        services: &Services,
        installed: &VerifiedInstallation,
    ) -> Result<()> {
        for service in &services.peripherals {
            self.confirm_service(target, services, installed, service)?;
        }
        Ok(())
    }

    pub(super) fn confirm_service(
        &self,
        target: &Target,
        services: &Services,
        installed: &VerifiedInstallation,
        service: &Service,
    ) -> Result<()> {
        // The Control readers own their authenticated attitude connections.
        if service.role != ServiceRole::Attitude
            && let Some(path) = self.listeners.get(&service.artifact)
        {
            confirm_listener(target, services, installed, service, path)?;
        } else {
            service.confirm_running(&services.manager, &installed.root, &installed.inputs, None)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListenerInstance {
    pub(super) invocation: String,
    pub(super) pid: u32,
    pub(super) uid: u32,
}

pub(super) fn confirm_listener(
    target: &Target,
    services: &Services,
    installed: &VerifiedInstallation,
    service: &Service,
    path: &Path,
) -> Result<ListenerInstance> {
    let manager = &services.manager;
    let invocation = manager.show(&service.unit, "InvocationID")?;
    ensure_hex(&invocation, 32).context("invalid provider systemd InvocationID")?;
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(target.probe_timeout_seconds.get()))
        .context("provider probe timeout is out of range")?;
    // Type=exec can report active before the launcher execs the provider.
    loop {
        console::remaining(deadline)?;
        ensure!(
            manager.show(&service.unit, "ActiveState")? == "active"
                && manager.show(&service.unit, "InvocationID")? == invocation,
            "managed provider {:?} exited or changed during readiness",
            service.artifact
        );
        match console::connect_unix(path) {
            Ok(socket) => {
                let pid =
                    service.confirm_running(manager, &installed.root, &installed.inputs, None)?;
                let peer = socket_peercred(&socket)?;
                let uid = installed.inputs.providers[&service.artifact]
                    .service_uid()
                    .map_or_else(|| effective_uid(pid), Ok)?;
                ensure!(
                    u32::try_from(peer.pid.as_raw_pid())? == pid && peer.uid.as_raw() == uid,
                    "managed provider {:?} listener belongs to a different process or UID",
                    service.artifact
                );
                ensure!(
                    manager.show(&service.unit, "InvocationID")? == invocation
                        && manager.show(&service.unit, "MainPID")?.parse::<u32>()? == pid,
                    "managed provider {:?} changed during readiness",
                    service.artifact
                );
                return Ok(ListenerInstance {
                    invocation,
                    pid,
                    uid,
                });
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) =>
            {
                std::thread::sleep(console::remaining(deadline)?.min(Duration::from_millis(50)))
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("probe managed listener {}", path.display()));
            }
        }
    }
}

fn effective_uid(pid: u32) -> Result<u32> {
    let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .context("provider process has no UID status")?;
    Ok(line
        .split_ascii_whitespace()
        .nth(1)
        .context("provider process has no effective UID")?
        .parse()?)
}

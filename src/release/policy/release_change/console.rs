// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::os::unix::net::UnixStream;

use rustix::net::{
    AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
    sockopt::socket_peercred,
};

use super::*;

const MAX_REPORT_BYTES: u64 = 32_768;

#[derive(Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct MotionActions {
    config_sha256: String,
    actions: Vec<MotionAction>,
    #[serde(default)]
    manual_actions: Vec<String>,
}

#[derive(Deserialize, Eq, PartialEq)]
struct MotionAction {
    id: String,
    #[serde(rename = "name")]
    _name: String,
    method_version: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    socket_path: PathBuf,
    task_socket: PathBuf,
    motion: Option<MotionActions>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Readiness {
    motion: Option<MotionActions>,
    task: TaskReachability,
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case", deny_unknown_fields)]
enum TaskReachability {
    AdmissionUnavailable,
    Open {
        generation: NonZeroU64,
        clock_epoch: String,
        release_sha256: String,
    },
    Unreachable,
}

pub(super) struct Console {
    uid: u32,
    configuration: Configuration,
}

impl Console {
    pub(super) fn read(
        root: &Path,
        inputs: &InstallInputs,
        console: &Service,
        skill: &ReleaseSkill,
    ) -> Result<Self> {
        let uid = inputs
            .providers
            .get(&console.artifact)
            .and_then(ProviderLaunch::service_uid)
            .context("full release activation requires an approved Console service UID")?;
        ensure!(
            skill.task_callers.contains(&uid),
            "the approved Console UID is not a Task principal of the installed Skill Runtime"
        );
        let command = provider_command(
            root,
            inputs,
            &console.artifact,
            &[],
            StartupPurpose::Ordinary,
        )?;
        let mut probe = Command::new(command.get_program());
        probe
            .current_dir(root)
            .args(["check-config", "--activation"])
            .args(command.get_args());
        let output = run_probe(&mut probe, None)?;
        let configuration: Configuration =
            response(output, "installed Console activation qualification")?;
        ensure!(
            configuration.socket_path.is_absolute()
                && configuration.socket_path != configuration.task_socket
                && configuration.task_socket == skill.task_socket,
            "Console does not select the approved Task socket and a distinct absolute readiness socket"
        );
        let mut actions = BTreeMap::new();
        let mut manual = BTreeSet::new();
        if let Some(motion) = &configuration.motion {
            ensure_hex(&motion.config_sha256, 64)
                .context("invalid Console motion configuration SHA-256")?;
            for action in &motion.actions {
                ensure!(
                    actions
                        .insert(action.id.clone(), action.method_version.clone())
                        .is_none(),
                    "Console reports a duplicate motion action"
                );
            }
            for action in &motion.manual_actions {
                ensure!(
                    manual.insert(action.clone()),
                    "Console reports a duplicate manual motion action"
                );
            }
        }
        ensure!(
            actions == skill.motion_methods && manual == skill.manual_motion_methods,
            "Console motion actions differ from the approved Skill methods"
        );
        Ok(Self { uid, configuration })
    }

    pub(super) fn confirm(
        &self,
        deployment: &Deployment<'_>,
        installed: &VerifiedInstallation,
        skill: &AdmissionInstance,
        state: AdmissionState,
    ) -> Result<()> {
        let service = deployment
            .services
            .console
            .as_ref()
            .context("missing managed Console")?;
        let manager = &deployment.services.manager;
        let invocation = manager.show(&service.unit, "InvocationID")?;
        ensure_hex(&invocation, 32).context("invalid Console systemd InvocationID")?;
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(
                deployment.target.probe_timeout_seconds.get(),
            ))
            .context("Console probe timeout is out of range")?;
        let (socket, pid) = loop {
            remaining(deadline)?;
            ensure!(
                manager.show(&service.unit, "InvocationID")? == invocation
                    && manager.show(&service.unit, "ActiveState")? == "active",
                "the selected Console instance exited or changed during readiness"
            );
            remaining(deadline)?;
            match connect_unix(&self.configuration.socket_path) {
                Ok(socket) => {
                    let pid = service.confirm_running(
                        manager,
                        &installed.root,
                        &installed.inputs,
                        None,
                    )?;
                    let peer = socket_peercred(&socket)?;
                    ensure!(
                        u32::try_from(peer.pid.as_raw_pid())? == pid
                            && peer.uid.as_raw() == self.uid,
                        "Console readiness socket is owned by a different instance or UID"
                    );
                    break (socket, pid);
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
                    std::thread::sleep(remaining(deadline)?.min(Duration::from_millis(50)));
                }
                Err(error) => {
                    return Err(error).context("connect to the installed Console readiness socket");
                }
            }
        };
        let report: Readiness = serde_json::from_slice(&read_report(socket, deadline)?)
            .context("decode installed Console readiness")?;
        ensure!(
            report.motion == self.configuration.motion,
            "the active Console motion configuration differs from the approved selection"
        );
        let matches = match (state, report.task) {
            (AdmissionState::Prepared, TaskReachability::AdmissionUnavailable) => true,
            (
                AdmissionState::Open,
                TaskReachability::Open {
                    generation,
                    clock_epoch,
                    release_sha256,
                },
            ) => {
                generation == skill.status.generation
                    && clock_epoch == skill.status.clock_epoch
                    && release_sha256 == skill.status.release_sha256
            }
            _ => false,
        };
        ensure!(
            matches,
            "Console Task preflight differs from the selected Skill admission"
        );
        ensure!(
            manager.show(&service.unit, "InvocationID")? == invocation
                && manager.show(&service.unit, "MainPID")?.parse::<u32>()? == pid,
            "the Console instance changed during readiness"
        );
        Ok(())
    }
}

pub(super) fn connect_unix(path: &Path) -> io::Result<UnixStream> {
    let address = SocketAddrUnix::new(path)?;
    let socket = UnixStream::from(socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?);
    connect(&socket, &address)?;
    socket.set_nonblocking(false)?;
    Ok(socket)
}

pub(super) fn remaining(deadline: Instant) -> io::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Console readiness deadline elapsed",
        ));
    }
    Ok(remaining)
}

fn read_report(mut socket: UnixStream, deadline: Instant) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        socket.set_read_timeout(Some(remaining(deadline)?))?;
        match socket.read(&mut buffer) {
            Ok(0) => {
                remaining(deadline)?;
                return Ok(bytes);
            }
            Ok(count) => {
                if bytes.len() + count > MAX_REPORT_BYTES as usize {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Console readiness report exceeds its size limit",
                    ));
                }
                bytes.extend_from_slice(&buffer[..count]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Console readiness deadline elapsed",
                ));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::thread;

    use super::*;

    #[test]
    fn a_full_unix_backlog_cannot_block_the_probe() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("console.sock");
        let listener = UnixListener::bind(&path)?;
        rustix::net::listen(&listener, 0)?;
        let _queued = UnixStream::connect(&path)?;
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(420));
            let _ = listener.accept();
        });
        let begin = Instant::now();
        let error = connect_unix(&path).expect_err("a saturated listener must return immediately");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(begin.elapsed() < Duration::from_millis(320));
        worker.join().expect("join queue release");
        Ok(())
    }

    #[test]
    fn an_incomplete_report_cannot_extend_the_deadline() -> Result<()> {
        let (reader, mut writer) = UnixStream::pair()?;
        let started = Instant::now();
        let deadline = started + Duration::from_millis(160);
        let worker = thread::spawn(move || {
            for chunk in br#"{"motion":null,"task":{"state":"unreachable"}}"#.chunks(8) {
                thread::sleep(Duration::from_millis(60));
                if writer.write_all(chunk).is_err() {
                    break;
                }
            }
        });
        let error = read_report(reader, deadline).expect_err("a partial report must time out");
        let elapsed = started.elapsed();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(elapsed >= Duration::from_millis(155) && elapsed < Duration::from_millis(320));
        worker.join().expect("join simulated reporting peer");
        Ok(())
    }
}

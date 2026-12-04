// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use super::{
    peripherals::{ListenerInstance, confirm_listener},
    *,
};

pub(super) struct Recorder {
    configuration: Configuration,
    user: String,
}

#[derive(PartialEq, Eq)]
pub(super) struct Configuration {
    socket: PathBuf,
    archive: PathBuf,
    console_uid: u32,
    service_uid: u32,
    timeout_ms: NonZeroU64,
}

impl Configuration {
    fn read(inputs: &InstallInputs, service: &Service) -> Result<Self> {
        let Some(ProviderLaunch::Arguments {
            arguments,
            service_uid,
            ..
        }) = inputs.providers.get(&service.artifact)
        else {
            bail!("managed Recorder requires approved launch arguments");
        };
        let command = arguments
            .iter()
            .map(|argument| argument.value(Path::new(PAYLOAD)))
            .collect::<Vec<_>>();
        let [
            serve,
            socket,
            archive,
            observations,
            console_uid,
            timeout,
            _,
        ] = command.as_slice()
        else {
            bail!("invalid managed Recorder launch arguments");
        };
        let socket = PathBuf::from(socket);
        let archive = PathBuf::from(archive);
        let observations = Path::new(observations);
        ensure!(
            serve == "serve"
                && socket.is_absolute()
                && archive.is_absolute()
                && observations.is_absolute()
                && socket != observations,
            "managed Recorder requires absolute archive and distinct socket paths"
        );
        let console_uid = console_uid
            .to_str()
            .context("invalid Recorder client UID")?
            .parse()?;
        let service_uid = service_uid.context("missing approved Recorder service UID")?;
        let actual_console_uid = inputs
            .providers
            .get(CONSOLE)
            .and_then(ProviderLaunch::service_uid);
        ensure!(
            Some(console_uid) == actual_console_uid && service_uid != console_uid,
            "managed Recorder requires a service UID distinct from the approved Console client"
        );
        let timeout_ms = timeout
            .to_str()
            .context("invalid Recorder timeout")?
            .parse()?;
        Ok(Self {
            socket,
            archive,
            console_uid,
            service_uid,
            timeout_ms,
        })
    }

    pub(super) fn ensure_same_storage(
        active: &InstallInputs,
        other: &InstallInputs,
        service: &Service,
    ) -> Result<()> {
        let before = Self::read(active, service)?;
        let after = Self::read(other, service)?;
        ensure!(
            (before.archive, before.service_uid) == (after.archive, after.service_uid),
            "full release activation must preserve the Recorder archive directory and service UID"
        );
        Ok(())
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, tag = "state", rename_all = "kebab-case")]
pub(super) enum RecorderClose {
    Pending,
    Closing {
        instance: ListenerInstance,
        id: Option<u64>,
    },
    Drained {
        instance: ListenerInstance,
        id: Option<u64>,
    },
}

impl RecorderClose {
    pub(super) fn validate(&self, stage: PolicyStage) -> Result<()> {
        ensure!(
            matches!(stage, PolicyStage::Closing | PolicyStage::Reconciling)
                || matches!((stage, self), (PolicyStage::Drained, Self::Drained { .. })),
            "activation has invalid Recorder settlement progress"
        );
        if let Self::Closing { instance, .. } | Self::Drained { instance, .. } = self {
            ensure_hex(&instance.invocation, 32)
                .context("invalid Recorder systemd InvocationID")?;
            ensure!(instance.pid != 0, "invalid Recorder MainPID");
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
enum Quiescence {
    Waiting { id: u64 },
    Drained { id: Option<u64> },
    Incomplete { id: u64, reason: String },
}

impl Recorder {
    pub(super) fn read(
        inputs: &InstallInputs,
        services: &Services,
        service: &Service,
    ) -> Result<Self> {
        let configuration = Configuration::read(inputs, service)?;
        let name = services.manager.show(&service.unit, "User")?;
        ensure!(
            !name.is_empty(),
            "managed Recorder requires a dedicated systemd User"
        );
        let user = run_probe(host_command(ID, "id")?.args(["-un", "--", &name]), None)?;
        ensure!(
            user.status.success(),
            "could not resolve the Recorder systemd User"
        );
        let user = std::str::from_utf8(&user.stdout)?.trim().to_owned();
        let uid = run_probe(host_command(ID, "id")?.args(["-u", "--", &user]), None)?;
        ensure!(
            uid.status.success()
                && std::str::from_utf8(&uid.stdout)?.trim().parse::<u32>()?
                    == configuration.service_uid,
            "Recorder systemd User differs from the approved Recorder service UID"
        );
        Ok(Self {
            configuration,
            user,
        })
    }

    pub(super) fn socket(&self) -> &Path {
        &self.configuration.socket
    }

    pub(super) fn close(
        &self,
        deployment: &Deployment<'_>,
        launch: &mut Launch,
        installed: &VerifiedInstallation,
        directory: &Path,
        settle: bool,
    ) -> Result<()> {
        let services = deployment.services;
        let service = services.recorder().context("missing managed Recorder")?;
        let progress = launch
            .pending_policy
            .as_ref()
            .and_then(|pending| pending.release.as_ref())
            .context("missing release progress for Recorder")?;
        let expected = match progress.recorder.clone() {
            None => return service.confirm_stopped(&services.manager),
            Some(RecorderClose::Drained { .. }) => return Ok(()),
            Some(RecorderClose::Pending) => None,
            Some(RecorderClose::Closing { instance, id }) => Some((instance, id)),
        };
        let observed = confirm_listener(
            deployment.target,
            services,
            installed,
            service,
            self.socket(),
        )
        .context("old Recorder is unavailable; release settlement remains pending")?;
        let (instance, old_id) = if let Some((instance, id)) = expected {
            ensure!(
                observed == instance,
                "the old Recorder instance changed; cannot settle the original recording {id:?}"
            );
            (instance, id)
        } else {
            // A crash after sending the first request can recover only from this same listener.
            Self::save(
                deployment,
                launch,
                directory,
                RecorderClose::Closing {
                    instance: observed.clone(),
                    id: None,
                },
            )?;
            (observed, None)
        };
        let first = self.quiesce(deployment, installed, service, &instance, old_id, false)?;
        let outcome = match first {
            Quiescence::Waiting { id } if settle => {
                ensure!(
                    old_id == Some(id),
                    "Recorder did not confirm the saved recording ID"
                );
                self.quiesce(deployment, installed, service, &instance, Some(id), true)?
            }
            outcome => outcome,
        };
        let observed = confirm_listener(
            deployment.target,
            services,
            installed,
            service,
            self.socket(),
        )?;
        ensure!(
            instance == observed,
            "Recorder instance changed while settling"
        );
        match outcome {
            Quiescence::Drained { id } => {
                ensure!(
                    old_id.is_none() || old_id == id,
                    "Recorder did not drain the original recording"
                );
                Self::save(
                    deployment,
                    launch,
                    directory,
                    RecorderClose::Drained { instance, id },
                )
            }
            Quiescence::Waiting { id } => {
                ensure!(
                    old_id.is_none() || old_id == Some(id),
                    "Recorder returned a different recording ID"
                );
                Self::save(
                    deployment,
                    launch,
                    directory,
                    RecorderClose::Closing {
                        instance,
                        id: Some(id),
                    },
                )?;
                ensure!(
                    !settle,
                    "Recorder is still waiting to seal recording {id}; the original observation services remain available"
                );
                Ok(())
            }
            Quiescence::Incomplete { id, reason } => {
                ensure!(
                    old_id.is_none() || old_id == Some(id),
                    "Recorder returned a different recording ID"
                );
                Self::save(
                    deployment,
                    launch,
                    directory,
                    RecorderClose::Closing {
                        instance,
                        id: Some(id),
                    },
                )?;
                bail!("Recorder could not seal recording {id}: {reason}")
            }
        }
    }

    fn quiesce(
        &self,
        deployment: &Deployment<'_>,
        installed: &VerifiedInstallation,
        service: &Service,
        instance: &ListenerInstance,
        id: Option<u64>,
        finish_recording: bool,
    ) -> Result<Quiescence> {
        let program = provider_command(
            &installed.root,
            &installed.inputs,
            &service.artifact,
            &[],
            StartupPurpose::Ordinary,
        )?;
        let mut command = deployment
            .target
            .probe(Path::new(program.get_program()), Some(&self.user))?;
        let budget = Duration::from_secs(deployment.target.probe_timeout_seconds.get());
        let timeout_ms = self.configuration.timeout_ms.get() as u128;
        command
            .current_dir(&installed.root)
            .arg("quiesce")
            .arg(self.socket())
            .arg(timeout_ms.min(budget.as_millis()).to_string())
            .arg(instance.pid.to_string())
            .arg(instance.uid.to_string())
            .stdin(Stdio::null());
        if let Some(id) = id {
            command.arg(id.to_string());
            if finish_recording {
                command.arg("recording");
            }
        }
        let output = run_probe(&mut command, Some(deployment.target.probe_timeout_seconds))?;
        let report: Quiescence = serde_json::from_slice(&output.stdout).with_context(|| {
            format!(
                "Recorder quiesce failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )
        })?;
        ensure!(
            output.status.success() != matches!(report, Quiescence::Incomplete { .. }),
            "Recorder quiesce returned inconsistent status"
        );
        Ok(report)
    }

    fn save(
        deployment: &Deployment<'_>,
        launch: &mut Launch,
        directory: &Path,
        state: RecorderClose,
    ) -> Result<()> {
        launch
            .pending_policy
            .as_mut()
            .and_then(|pending| pending.release.as_mut())
            .context("missing release progress for Recorder")?
            .recorder = Some(state);
        deployment.activate(launch, directory)
    }
}

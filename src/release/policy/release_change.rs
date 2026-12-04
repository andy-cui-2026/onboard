// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

mod console;
mod peripherals;
mod recorder;

use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

use super::*;
use crate::release::qualification::ReleaseSkill;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::release) struct ReleaseProgress {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    service_starts: BTreeMap<String, ControlStartMarker>,
    #[serde(skip_serializing_if = "Option::is_none")]
    admission: Option<AdmissionInstance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gimbal: Option<GimbalClose>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recorder: Option<recorder::RecorderClose>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum GimbalClose {
    Pending,
    Settling,
    Drained,
}

impl ReleaseProgress {
    pub(super) fn closing(gimbal: bool, recorder: bool) -> Self {
        Self {
            gimbal: gimbal.then_some(GimbalClose::Pending),
            recorder: recorder.then_some(recorder::RecorderClose::Pending),
            ..Self::default()
        }
    }

    pub(in crate::release) fn settles_gimbal(&self) -> bool {
        self.gimbal == Some(GimbalClose::Settling)
    }

    pub(in crate::release) fn prepares(&self, id: &str) -> bool {
        self.service_starts.contains_key(id)
    }

    pub(super) fn service_may_have_started(
        &self,
        deployment: &Deployment<'_>,
        service: Option<&Service>,
    ) -> Result<bool> {
        let Some(service) = service else {
            return Ok(false);
        };
        let Some(before) = self.service_starts.get(&service.artifact) else {
            return Ok(false);
        };
        let state = deployment
            .services
            .manager
            .show(&service.unit, "ActiveState")?;
        Ok(!matches!(state.as_str(), "inactive" | "failed")
            || !before.same_main_start(&deployment.start_marker(&service.unit)?))
    }

    pub(in crate::release) fn validate(&self, stage: PolicyStage) -> Result<()> {
        ensure!(
            (stage == PolicyStage::Opening) == self.admission.is_some()
                && (matches!(stage, PolicyStage::Preparing | PolicyStage::Opening)
                    || self.service_starts.is_empty()),
            "activation has invalid release preparation progress"
        );
        ensure!(
            matches!(
                (stage, self.gimbal),
                (_, None)
                    | (PolicyStage::Closing | PolicyStage::Reconciling, Some(_))
                    | (PolicyStage::Drained, Some(GimbalClose::Drained))
            ),
            "activation has invalid G474 settlement progress"
        );
        if let Some(recorder) = &self.recorder {
            recorder.validate(stage)?;
        }
        if let Some(instance) = &self.admission {
            ensure_hex(&instance.invocation, 32).context("invalid Skill systemd InvocationID")?;
            ensure_hex(&instance.status.release_sha256, 64)
                .context("invalid Skill release digest")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct AdmissionInstance {
    invocation: String,
    status: AdmissionIdentity,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct AdmissionIdentity {
    generation: NonZeroU64,
    clock_epoch: String,
    release_sha256: String,
    peer_pid: u32,
    peer_uid: u32,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum AdmissionState {
    Prepared,
    Open,
    Closed,
}

#[derive(Deserialize)]
struct AdmissionReport {
    state: AdmissionState,
    #[serde(flatten)]
    identity: AdmissionIdentity,
}

pub(super) struct ReleaseChange {
    plans: BTreeMap<PathBuf, ReleasePlan>,
    task_user: String,
}

struct ReleasePlan {
    skill: ReleaseSkill,
    console: Option<console::Console>,
    peripherals: peripherals::Peripherals,
}

pub fn deploy_release(
    target: &str,
    manifest: &Path,
    archive: &Path,
    profile: &Path,
    manifest_sha256: &str,
    profile_sha256: &str,
) -> Result<()> {
    let (settings, _lock) = lock_target(target)?;
    let directory = settings
        .activation
        .parent()
        .context("activation requires a parent")?;
    ensure_hex(manifest_sha256, 64).context("invalid approved release manifest SHA-256")?;
    ensure_hex(profile_sha256, 64).context("invalid approved release profile SHA-256")?;
    let active = Launch::read(&settings.activation)?;
    let installed = verify_installation(&active)?;
    let services = settings.services(&installed.inputs)?;
    let [skill] = services.skills.as_slice() else {
        bail!("full release activation requires one Skill Runtime");
    };
    let task_user = settings
        .task_probe_user
        .as_ref()
        .context("full release activation requires an approved Task probe user")?;
    let uid = run_probe(host_command(ID, "id")?.args(["-u", "--", task_user]), None)?;
    ensure!(
        uid.status.success(),
        "could not resolve the approved Task probe user"
    );
    let task_uid = std::str::from_utf8(&uid.stdout)?.trim().parse()?;

    let inputs = read_inputs(manifest, profile, Some((manifest_sha256, profile_sha256)))?;
    ensure_matching_services(&settings, &services, &installed.inputs, &inputs)?;
    let digest = Hashed::new(regular_file(archive)?).finish()?;
    ensure!(
        digest == inputs.manifest.archive_sha256,
        "release archive SHA-256 differs from the approved manifest"
    );

    let mut change = ReleaseChange {
        plans: BTreeMap::new(),
        task_user: task_user.clone(),
    };
    change.add_plan(&installed, &services, skill, task_uid)?;
    let pending = active.pending_policy.as_ref();
    let is_active = matches_pins(&active, manifest_sha256, profile_sha256);
    let already_selected = pending.is_none() && is_active;
    let selected;
    if let Some(pending) = pending {
        ensure!(
            pending.release.is_some(),
            "a single model deployment is pending"
        );
        let replacement_selected = matches!(
            pending.stage,
            PolicyStage::Starting | PolicyStage::Preparing | PolicyStage::Opening
        ) == (pending.transfer == PolicyTransfer::Replace);
        let requested = if replacement_selected {
            &active
        } else {
            &pending.counterpart
        };
        ensure!(
            matches_pins(requested, manifest_sha256, profile_sha256),
            "release manifest or Profile differs from the pending deployment request"
        );
        let counterpart = verify_installation(&pending.counterpart)?;
        ensure_matching_services(&settings, &services, &installed.inputs, &counterpart.inputs)?;
        change.add_plan(&counterpart, &services, skill, task_uid)?;
        selected = active.clone();
    } else if already_selected {
        selected = active.clone();
    } else {
        services.confirm_current(&installed.root, &installed.inputs, None)?;
        let peripherals = &change.plan(&installed)?.peripherals;
        for service in &services.peripherals {
            if service.role == ServiceRole::RealtimeRelay
                && matches!(
                    services
                        .manager
                        .show(&service.unit, "ActiveState")?
                        .as_str(),
                    "inactive" | "failed"
                )
            {
                service.confirm_stopped(&services.manager)?;
            } else {
                peripherals.confirm_service(&settings, &services, &installed, service)?;
            }
        }
        let installation = settings
            .installations
            .join(format!("{manifest_sha256}-{profile_sha256}"))
            .join("board");
        let next = Launch::new(
            installation,
            manifest_sha256.to_owned(),
            profile_sha256.to_owned(),
        );
        if next.installation.exists() {
            let candidate = verify_installation(&next)?;
            qualification::validate(&candidate.root, &candidate.inputs)?;
            change.add_plan(&candidate, &services, skill, task_uid)?;
        } else {
            let generation = next
                .installation
                .parent()
                .context("release installation requires a parent")?;
            publish(generation, |root| {
                let staged = root.join("board");
                install_prepared(&inputs, archive, &staged)?;
                let plan = ReleasePlan::read(&staged, &inputs, &services, skill, task_uid)?;
                change.plans.insert(next.installation.clone(), plan);
                Ok(())
            })?;
        }
        let mut closing = active.clone();
        closing.pending_policy = Some(PendingPolicy {
            stage: PolicyStage::Closing,
            transfer: PolicyTransfer::Replace,
            counterpart: Box::new(next),
            mode: None,
            counterpart_model_sha256: None,
            model_sha256: None,
            release: Some(ReleaseProgress::closing(
                services.gimbal().is_some(),
                services.recorder().is_some(),
            )),
            control_start: None,
        });
        selected = closing;
    }

    let deployment = Deployment {
        target: &settings,
        services: &services,
        policy: None,
        release: Some(&change),
    };
    if already_selected {
        services.confirm_current(&installed.root, &installed.inputs, None)?;
        let (instance, admission) = change.admission(&deployment, &installed, skill, None)?;
        ensure!(
            admission == AdmissionState::Open,
            "the selected release is closed to Task admission"
        );
        change.confirm_running_services(&deployment, &installed, &instance)?;
    } else {
        if pending.is_none() {
            deployment.activate(&selected, directory)?;
        }
        deployment.resume(&selected, &installed, directory)?;
    }

    let resolved = Launch::read(&settings.activation)?;
    ensure!(
        resolved.pending_policy.is_none(),
        "release deployment still requires reconciliation"
    );
    ensure!(
        matches_pins(&resolved, manifest_sha256, profile_sha256),
        "release activation failed; restored the original installation {}",
        resolved.installation.display()
    );
    println!(
        "{}",
        serde_json::to_string(&json!({
            "installation": resolved.installation, "manifest_sha256": resolved.manifest_sha256,
            "profile_sha256": resolved.profile_sha256, "changed": !already_selected && pending.is_none(),
        }))?
    );
    Ok(())
}

fn matches_pins(launch: &Launch, manifest: &str, profile: &str) -> bool {
    launch.manifest_sha256 == manifest && launch.profile_sha256 == profile
}

fn ensure_matching_services(
    target: &Target,
    services: &Services,
    active: &InstallInputs,
    other: &InstallInputs,
) -> Result<()> {
    ensure!(
        active.policy_services == other.policy_services,
        "release installations have different approved systemd service members"
    );
    ensure!(
        active
            .providers
            .get(ATTITUDE)
            .and_then(ProviderLaunch::iio_preparation)
            == other
                .providers
                .get(ATTITUDE)
                .and_then(ProviderLaunch::iio_preparation),
        "full release activation must preserve the approved BMI088 IIO preparation"
    );
    ensure_same_ledger(active, other, CONTROL, "ledger")?;
    let skill = services
        .skills
        .first()
        .context("missing managed Skill Runtime")?;
    ensure_same_ledger(active, other, &skill.artifact, "database_path")?;
    let other_services = target.services(other)?;
    ensure!(
        services
            .peripherals
            .iter()
            .map(|service| (&service.artifact, service.role))
            .eq(other_services
                .peripherals
                .iter()
                .map(|service| (&service.artifact, service.role))),
        "release installations disagree on a managed provider's role"
    );
    if services.gimbal().is_some() {
        ensure_same_ledger(active, other, GIMBAL_CONTROL, "ledger")?;
    }
    if let Some(service) = services.recorder() {
        recorder::Configuration::ensure_same_storage(active, other, service)?;
    }
    let bound = active
        .policy_services
        .as_ref()
        .context("missing managed release services")?;
    for inputs in [active, other] {
        for id in inputs.providers.keys() {
            ensure!(
                bound.units.contains_key(id),
                "configured provider {id:?} is outside the full release activation"
            );
        }
    }
    ensure!(
        services.console.is_some() == bound.units.contains_key(CONSOLE),
        "the configured Console must use the approved activation unit"
    );
    Ok(())
}

fn ensure_same_ledger(
    active: &InstallInputs,
    other: &InstallInputs,
    artifact: &str,
    key: &str,
) -> Result<()> {
    let configured_ledger = |inputs: &InstallInputs| -> Result<PathBuf> {
        let bytes = inputs
            .providers
            .get(artifact)
            .and_then(ProviderLaunch::config)
            .with_context(|| format!("missing file configuration for {artifact:?}"))?;
        let settings: serde_json::Value = serde_json::from_slice(bytes)?;
        let path = settings
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(PathBuf::from)
            .with_context(|| format!("{artifact:?} does not name its ledger"))?;
        ensure!(
            path.is_absolute(),
            "{artifact:?} must use an absolute ledger path"
        );
        Ok(path)
    };
    ensure!(
        configured_ledger(active)? == configured_ledger(other)?,
        "full release activation must preserve the installed {artifact:?} ledger"
    );
    Ok(())
}

impl ReleasePlan {
    fn read(
        root: &Path,
        inputs: &InstallInputs,
        services: &Services,
        skill: &Service,
        task_uid: u32,
    ) -> Result<Self> {
        let skill = qualification::release_skill(root, inputs, &skill.artifact)?;
        ensure!(
            skill.task_callers.contains(&task_uid),
            "the approved Task probe user is not a principal of the installed Skill Runtime"
        );
        let console = services
            .console
            .as_ref()
            .map(|console| console::Console::read(root, inputs, console, &skill))
            .transpose()?;
        let peripherals = peripherals::Peripherals::read(root, inputs, services)?;
        Ok(Self {
            skill,
            console,
            peripherals,
        })
    }
}

impl ReleaseChange {
    fn add_plan(
        &mut self,
        installed: &VerifiedInstallation,
        services: &Services,
        skill: &Service,
        task_uid: u32,
    ) -> Result<()> {
        let plan = ReleasePlan::read(
            &installed.root,
            &installed.inputs,
            services,
            skill,
            task_uid,
        )?;
        self.plans.insert(installed.root.clone(), plan);
        Ok(())
    }

    pub(super) fn check_modes(
        &self,
        deployment: &Deployment<'_>,
        installed: &VerifiedInstallation,
        running_binding: &str,
    ) -> Result<()> {
        let plan = self.plan(installed)?;
        for (mode, binding) in &plan.skill.modes {
            let selection = describe_policy(
                &installed.root,
                &installed.inputs,
                mode,
                Some(deployment.target.probe_timeout_seconds),
            )?;
            ensure!(
                &selection.binding == binding && selection.binding == running_binding,
                "the running Control binding differs from the approved motion selection"
            );
            let model = pinned_policy_sha256(&installed.inputs, &selection.model.path, None)?;
            deployment.query(installed, &selection, model)?;
        }
        Ok(())
    }

    fn plan(&self, installed: &VerifiedInstallation) -> Result<&ReleasePlan> {
        self.plans
            .get(&installed.root)
            .context("missing installed Skill release selection")
    }

    pub(super) fn finish(
        &self,
        deployment: &Deployment<'_>,
        selected: &Launch,
        installed: &VerifiedInstallation,
        directory: &Path,
    ) -> Result<()> {
        let mut next = selected.clone();
        let pending = next
            .pending_policy
            .as_mut()
            .context("missing pending release")?;
        let progress = pending
            .release
            .as_mut()
            .context("missing release progress")?;
        let skill = &deployment.services.skills[0];
        if pending.stage == PolicyStage::Preparing {
            let prepared = (|| {
                deployment.ready(selected, None)?;
                let peripherals = &self.plan(installed)?.peripherals;
                for service in &deployment.services.peripherals {
                    if service.role != ServiceRole::Attitude {
                        self.ensure_service(deployment, &mut next, installed, directory, service)?;
                    }
                    peripherals.confirm_service(
                        deployment.target,
                        deployment.services,
                        installed,
                        service,
                    )?;
                    if service.role == ServiceRole::Gimbal {
                        let status =
                            deployment.manage_provider(installed, &service.artifact, "status")?;
                        ensure!(
                            status.state == "Standby",
                            "G474 reports {}, expected Standby",
                            status.state
                        );
                    }
                }
                self.ensure_service(deployment, &mut next, installed, directory, skill)?;
                if let Some(console) = &deployment.services.console {
                    self.ensure_service(deployment, &mut next, installed, directory, console)?;
                }
                let (instance, state) =
                    self.admission(deployment, installed, skill, Some(PolicyStage::Preparing))?;
                ensure!(
                    state == AdmissionState::Prepared,
                    "candidate Skill is not prepared"
                );
                if let Some(console) = &self.plan(installed)?.console {
                    console.confirm(deployment, installed, &instance, AdmissionState::Prepared)?;
                }
                Ok(instance)
            })();
            let pending = next
                .pending_policy
                .as_mut()
                .context("missing pending release")?;
            let instance = match prepared {
                Ok(instance) => instance,
                Err(error) if pending.transfer == PolicyTransfer::Replace => {
                    return deployment.restore(selected, pending, directory, error);
                }
                Err(error) => return Err(error).context("could not prepare the restored release"),
            };
            pending.stage = PolicyStage::Opening;
            pending
                .release
                .as_mut()
                .context("missing release progress")?
                .admission = Some(instance);
            deployment.activate(&next, directory)?;
        } else {
            ensure!(
                progress.admission.is_some(),
                "opening has no recorded Skill instance"
            );
        }

        let pending = next
            .pending_policy
            .as_ref()
            .context("missing pending release")?;
        let expected = pending
            .release
            .as_ref()
            .and_then(|progress| progress.admission.as_ref())
            .context("opening has no recorded Skill instance")?;
        let manager = &deployment.services.manager;
        let reject = |reason| self.rejected_opening(deployment, &next, pending, directory, reason);
        let still_selected = || -> Result<bool> {
            Ok(
                manager.show(&skill.unit, "InvocationID")? == expected.invocation
                    && manager.show(&skill.unit, "MainPID")?.parse::<u32>()?
                        == expected.status.peer_pid,
            )
        };
        if !still_selected()? {
            return reject("prepared Skill instance has exited or changed");
        }
        let pid = Pid::from_raw(i32::try_from(expected.status.peer_pid)?)
            .context("invalid prepared Skill PID")?;
        let pidfd = match pidfd_open(pid, PidfdFlags::empty()) {
            Ok(pidfd) => pidfd,
            Err(rustix::io::Errno::SRCH) => {
                return reject(
                    "prepared Skill instance exited before its admission could be checked",
                );
            }
            Err(error) => return Err(error).context("open the prepared Skill process descriptor"),
        };
        let opening_state = || -> Result<Option<AdmissionState>> {
            match self.admission(deployment, installed, skill, Some(PolicyStage::Opening)) {
                Ok((observed, state)) => {
                    Ok((&observed == expected && state != AdmissionState::Closed).then_some(state))
                }
                Err(error) => {
                    // A deactivating instance can still be draining the same admission.
                    if still_selected()? {
                        return Err(error);
                    }
                    Ok(None)
                }
            }
        };
        let Some(state) = opening_state()? else {
            return reject("prepared Skill generation changed or its admission is closed");
        };
        if state == AdmissionState::Prepared {
            let readiness = (|| -> Result<()> {
                deployment.ready(&next, None)?;
                self.plan(installed)?.peripherals.confirm(
                    deployment.target,
                    deployment.services,
                    installed,
                )?;
                if let Some(console) = &self.plan(installed)?.console {
                    console.confirm(deployment, installed, expected, AdmissionState::Prepared)?;
                }
                deployment.confirm_body_feedback(installed)
            })();
            let active = manager.show(&skill.unit, "ActiveState")? == "active";
            if !still_selected()? {
                return reject(
                    "prepared Skill instance exited or changed before opening admission",
                );
            }
            ensure!(
                active,
                "the selected Skill instance is no longer active; retry the pending opening"
            );
            if let Err(error) = readiness {
                if pending.transfer == PolicyTransfer::Replace {
                    return deployment.restore(&next, pending, directory, error);
                }
                return Err(error)
                    .context("could not confirm the restored release before admission");
            }
            match pidfd_send_signal(&pidfd, Signal::USR1) {
                Ok(()) => {}
                Err(rustix::io::Errno::SRCH) => {
                    return reject("prepared Skill instance exited before opening admission");
                }
                Err(error) => return Err(error).context("open the prepared Skill admission"),
            }
            let started = Instant::now();
            let timeout = Duration::from_secs(deployment.target.probe_timeout_seconds.get());
            loop {
                let Some(state) = opening_state()? else {
                    return reject("prepared Skill generation changed or closed during admission");
                };
                if state == AdmissionState::Open {
                    break;
                }
                let remaining = timeout.saturating_sub(started.elapsed());
                ensure!(
                    !remaining.is_zero(),
                    "prepared Skill did not confirm admission"
                );
                std::thread::sleep(remaining.min(Duration::from_millis(50)));
            }
        }
        if let Err(error) = self.confirm_running_services(deployment, installed, expected) {
            if pending.transfer == PolicyTransfer::Replace {
                return deployment.restore(&next, pending, directory, error);
            }
            return Err(error).context("could not confirm the restored release");
        }
        next.pending_policy = None;
        deployment
            .activate(&next, directory)
            .context("Skill confirmed admission; could not persist the selected release")
    }

    fn confirm_running_services(
        &self,
        deployment: &Deployment<'_>,
        installed: &VerifiedInstallation,
        instance: &AdmissionInstance,
    ) -> Result<()> {
        let services = deployment.services;
        services.control.confirm_running(
            &services.manager,
            &installed.root,
            &installed.inputs,
            None,
        )?;
        self.plan(installed)?
            .peripherals
            .confirm(deployment.target, services, installed)?;
        if let Some(console) = &self.plan(installed)?.console {
            console.confirm(deployment, installed, instance, AdmissionState::Open)?;
        }
        deployment.confirm_body_feedback(installed)
    }

    pub(super) fn close_recorder(
        &self,
        deployment: &Deployment<'_>,
        launch: &mut Launch,
        installed: &VerifiedInstallation,
        directory: &Path,
        settle: bool,
    ) -> Result<()> {
        let plan = self.plan(installed)?;
        let Some(recorder) = &plan.peripherals.recorder else {
            return Ok(());
        };
        recorder.close(deployment, launch, installed, directory, settle)
    }

    pub(super) fn settle_gimbal(
        &self,
        deployment: &Deployment<'_>,
        launch: &mut Launch,
        installed: &VerifiedInstallation,
        directory: &Path,
    ) -> Result<()> {
        let Some(gimbal) = deployment.services.gimbal() else {
            return Ok(());
        };
        let manager = &deployment.services.manager;
        let progress = |launch: &Launch| {
            launch
                .pending_policy
                .as_ref()
                .and_then(|pending| pending.release.as_ref())
                .and_then(|progress| progress.gimbal)
        };
        match progress(launch) {
            None => return gimbal.confirm_stopped(manager),
            Some(GimbalClose::Drained) => return Ok(()),
            Some(GimbalClose::Settling | GimbalClose::Pending) => {}
        }

        let mut state = manager.show(&gimbal.unit, "ActiveState")?;
        if state == "activating" {
            state = deployment.wait_for_start(&gimbal.unit)?;
        }
        if state != "active" {
            gimbal.confirm_stopped(manager)?;
            Self::set_gimbal(launch, GimbalClose::Settling)?;
            deployment.activate(launch, directory)?;
            manager.unit("start", &gimbal.unit)?;
        }
        let stage = launch.pending_policy.as_ref().map(|pending| pending.stage);
        gimbal.confirm_running(manager, &installed.root, &installed.inputs, stage)?;
        let status = deployment.manage_provider(installed, &gimbal.artifact, "drain")?;
        ensure!(
            status.state == "Drained",
            "original installation remains selected; G474 reports {}, expected Drained",
            status.state
        );
        Self::set_gimbal(launch, GimbalClose::Drained)?;
        deployment.activate(launch, directory)
    }

    fn set_gimbal(launch: &mut Launch, state: GimbalClose) -> Result<()> {
        launch
            .pending_policy
            .as_mut()
            .and_then(|pending| pending.release.as_mut())
            .context("missing release progress for G474")?
            .gimbal = Some(state);
        Ok(())
    }

    pub(super) fn stop_peripherals(
        &self,
        deployment: &Deployment<'_>,
        installed: &VerifiedInstallation,
    ) -> Result<()> {
        let services = deployment.services;
        for service in services.peripherals.iter().rev() {
            match services
                .manager
                .show(&service.unit, "ActiveState")?
                .as_str()
            {
                "active" => {
                    service.confirm_running(
                        &services.manager,
                        &installed.root,
                        &installed.inputs,
                        Some(PolicyStage::Drained),
                    )?;
                    services.manager.unit("stop", &service.unit)?;
                }
                "activating" | "deactivating" => services.manager.unit("stop", &service.unit)?,
                "inactive" | "failed" => {}
                state => bail!(
                    "cannot stop managed service {:?} while it is {state}",
                    service.unit
                ),
            }
            service.confirm_stopped(&services.manager)?;
        }
        Ok(())
    }

    fn rejected_opening(
        &self,
        deployment: &Deployment<'_>,
        launch: &Launch,
        pending: &PendingPolicy,
        directory: &Path,
        reason: &str,
    ) -> Result<()> {
        if pending.transfer == PolicyTransfer::Replace {
            return deployment.restore(launch, pending, directory, anyhow::anyhow!("{reason}"));
        }
        bail!("could not open admission for the restored release: {reason}");
    }

    fn ensure_service(
        &self,
        deployment: &Deployment<'_>,
        launch: &mut Launch,
        installed: &VerifiedInstallation,
        directory: &Path,
        service: &Service,
    ) -> Result<()> {
        let manager = &deployment.services.manager;
        let state = manager.show(&service.unit, "ActiveState")?;
        if state == "activating" {
            ensure!(
                deployment.wait_for_start(&service.unit)? == "active",
                "prepared service {:?} failed during startup",
                service.unit
            );
        } else if matches!(state.as_str(), "inactive" | "failed") {
            service.confirm_stopped(manager)?;
            let marker = deployment.start_marker(&service.unit)?;
            let progress = launch
                .pending_policy
                .as_mut()
                .and_then(|pending| pending.release.as_mut())
                .context("missing release progress")?;
            if let Some(before) = progress.service_starts.get(&service.artifact) {
                ensure!(
                    !marker.attempted_since(before),
                    "prepared service {:?} already failed to start",
                    service.unit
                );
            } else {
                progress
                    .service_starts
                    .insert(service.artifact.clone(), marker);
                deployment.activate(launch, directory)?;
            }
            manager.unit("start", &service.unit)?;
        }
        if service.role == ServiceRole::Skill {
            service.confirm_running(
                manager,
                &installed.root,
                &installed.inputs,
                Some(PolicyStage::Preparing),
            )?;
        }
        Ok(())
    }

    fn admission(
        &self,
        deployment: &Deployment<'_>,
        installed: &VerifiedInstallation,
        skill: &Service,
        stage: Option<PolicyStage>,
    ) -> Result<(AdmissionInstance, AdmissionState)> {
        let manager = &deployment.services.manager;
        let plan = &self.plan(installed)?.skill;
        let invocation = manager.show(&skill.unit, "InvocationID")?;
        ensure_hex(&invocation, 32).context("invalid Skill systemd InvocationID")?;
        let pid = skill.confirm_running(manager, &installed.root, &installed.inputs, stage)?;
        let program = provider_command(
            &installed.root,
            &installed.inputs,
            &skill.artifact,
            &[],
            StartupPurpose::Ordinary,
        )?;
        let timeout_ms = deployment
            .target
            .probe_timeout_seconds
            .get()
            .checked_mul(1_000)
            .context("Task probe timeout is out of range")?;
        let mut command = deployment
            .target
            .probe(Path::new(program.get_program()), Some(&self.task_user))?;
        command
            .current_dir(&installed.root)
            .args(["check-admission", "--socket"])
            .arg(&plan.task_socket)
            .args([
                "--peer-pid",
                &pid.to_string(),
                "--peer-uid",
                &plan.service_uid.to_string(),
                "--timeout-ms",
                &timeout_ms.to_string(),
            ]);
        let output = run_probe(&mut command, Some(deployment.target.probe_timeout_seconds))?;
        let AdmissionReport { identity, state } =
            response(output, "installed Skill check-admission")?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        ensure!(
            identity.peer_pid == pid
                && identity.peer_uid == plan.service_uid
                && identity.release_sha256 == plan.release_sha256
                && identity.clock_epoch == boot.trim()
                && manager.show(&skill.unit, "InvocationID")? == invocation
                && manager.show(&skill.unit, "MainPID")?.parse::<u32>()? == pid,
            "the Skill admission reply differs from the approved service instance"
        );
        Ok((
            AdmissionInstance {
                invocation,
                status: identity,
            },
            state,
        ))
    }
}

// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::{
    collections::BTreeSet,
    io::Seek,
    num::{NonZeroU64, NonZeroUsize},
    process::{Output, Stdio},
    time::Duration,
};

use serde_json::{Value, json};

use super::process::{PROBE_TIMEOUT, probe_output};
use super::*;
use crate::contract::{
    ATTITUDE, ATTITUDE_PROFILE, BoardApplication, FLEET_CONTROL, MediaProvider, REALTIME_RELAY_WIRE,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    config_sha256: String,
    control_skill_endpoint_requirements: Vec<Requirement>,
    control_skill_endpoint_offers: Vec<Endpoint>,
    fleet_observation_only: Option<bool>,
    s2_bridge_requirements: Option<Vec<S2Bridge>>,
    motion_qualification: Option<MotionQualification>,
    task_api: Option<TaskEndpoint>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskEndpoint {
    socket_path: PathBuf,
    principal_uids: BTreeSet<u32>,
}

#[derive(Deserialize)]
struct MotionQualification {
    library: PathBuf,
    library_sha256: String,
    entries: Vec<MotionEntry>,
    task_methods: Vec<TaskMethod>,
}

#[derive(Deserialize)]
struct MotionEntry {
    id: String,
    report: PathBuf,
    bindings: Vec<MotionBinding>,
}

#[derive(Deserialize)]
struct MotionBinding {
    binding_id: String,
    evidence_source: String,
    dispatch: Dispatch,
    motion_basis: Value,
}

#[derive(Deserialize, Serialize)]
struct TaskMethod {
    contract_id: String,
    version: String,
    manual_authorization_ms: Option<NonZeroU64>,
    steps: Vec<TaskStep>,
    #[serde(flatten)]
    other: BTreeMap<String, Value>,
}

#[derive(Deserialize, Serialize)]
struct TaskStep {
    entry_id: String,
    binding_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_targets: Option<Vec<Value>>,
    #[serde(flatten)]
    other: BTreeMap<String, Value>,
}

impl TaskMethod {
    fn direct_step(&self) -> Option<&TaskStep> {
        let [step] = self.steps.as_slice() else {
            return None;
        };
        (self.contract_id == step.entry_id
            && self
                .other
                .get("locomotion_session")
                .is_none_or(|value| value == false)
            && self.other.get("decision").is_none_or(Value::is_null)
            && step.other.get("previous_result").is_none_or(Value::is_null))
        .then_some(step)
    }
}

#[derive(Deserialize)]
struct ConfiguredMethods {
    task_methods: Vec<TaskMethod>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckedMotion {
    bounded_motion: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadedPolicy {
    binding: String,
    mode: String,
    model_sha256: String,
    motion_protection_sha256: String,
    runtime_sha256: String,
    assets: PolicyAssets,
    transition_grid: Option<Value>,
    tracking_grid: Value,
    receipt_capacity: NonZeroU64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyAssets {
    model: PathBuf,
    manifest: PathBuf,
    runtime: PathBuf,
    transition: Option<TransitionAssets>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransitionAssets {
    direction: String,
    reference: PathBuf,
}

#[derive(Deserialize)]
struct PolicyManifest {
    contract: String,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConsoleConfiguration {
    realtime_relay: Option<RelayEndpoint>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RelayEndpoint {
    socket_path: PathBuf,
    uid: u32,
    protocol: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RelayConfiguration {
    config_sha256: String,
    socket_path: PathBuf,
    console_uid: u32,
    protocol: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostConfiguration {
    config_sha256: String,
    s2_bridge_offer: S2Bridge,
}

#[derive(Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct S2Bridge {
    socket_path: PathBuf,
    frame_bytes: NonZeroUsize,
    release_digest: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    socket_path: PathBuf,
    connections: NonZeroUsize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Requirement {
    socket_path: PathBuf,
    connections: NonZeroUsize,
    dispatch: Vec<Dispatch>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Dispatch {
    run_binding: String,
    mode: String,
    resources: Vec<String>,
}

#[derive(Serialize)]
struct Claim<'a> {
    socket_path: &'a Path,
    uid: u32,
    #[serde(flatten)]
    selection: &'a Dispatch,
}

enum ConfigCheck<'a> {
    Provider,
    Control(&'a [Claim<'a>]),
    ServiceUid(u32),
}

#[derive(Default)]
struct Demand {
    connections: usize,
    dispatch: Vec<(u32, Dispatch)>,
}

pub(super) fn validate(root: &Path, inputs: &InstallInputs) -> Result<()> {
    let root = root.canonicalize()?;
    let payload = root.join(PAYLOAD);
    let package = &inputs.manifest.release.board_runtime;
    let mut required = BTreeMap::<PathBuf, Demand>::new();
    let mut controls = Vec::new();
    let mut motion_reports = Vec::new();
    let mut bridge_requirements = BTreeSet::new();
    let mut bridge_offers = BTreeMap::new();
    let mut realtime_relay = None;
    let mut console = None;
    for (id, provider) in &inputs.providers {
        if let ProviderLaunch::Media(media) = provider {
            check_media(&root, id, media)?;
            continue;
        }
        let artifact = package.artifact(id).context("missing staged provider")?;
        if id == ATTITUDE {
            let ProviderLaunch::Arguments { arguments, .. } = provider else {
                anyhow::bail!("body attitude provider requires argument configuration");
            };
            let mut probe = command(&root, &payload, artifact);
            probe
                .arg("check-config")
                .args(arguments.iter().map(|arg| arg.value(&payload)));
            let report = checked(id, probe_output(&mut probe, PROBE_TIMEOUT)?)?;
            ensure!(
                report.strip_suffix(b"\n") == Some(ATTITUDE_PROFILE.as_bytes()),
                "body attitude provider reported a different configuration version"
            );
        } else if artifact.is_board_control() {
            controls.push((artifact, provider));
        } else if artifact.is_skill_provider() {
            let (report, motion) = skill_report(&root, package, artifact, provider, PROBE_TIMEOUT)?;
            ensure!(
                report.control_skill_endpoint_offers.is_empty(),
                "Skill Runtime {id:?} reported a Control endpoint offer"
            );
            bridge_requirements.extend(report.s2_bridge_requirements.with_context(|| {
                format!("Skill Runtime {id:?} did not report its S2 bridge requirements")
            })?);
            if !motion.entries.is_empty() {
                let [control] = report.control_skill_endpoint_requirements.as_slice() else {
                    anyhow::bail!("Skill Runtime {id:?} must select one Fleet endpoint for motion");
                };
                motion_reports.push((artifact, control.socket_path.clone(), motion));
            }
            for requirement in report.control_skill_endpoint_requirements {
                let demand = required.entry(requirement.socket_path).or_default();
                demand.connections = demand
                    .connections
                    .checked_add(requirement.connections.get())
                    .context("Skill device connection budget overflows")?;
                if !requirement.dispatch.is_empty() {
                    let uid = provider.service_uid().with_context(|| {
                        format!(
                            "Skill Runtime {id:?} requires an approved service_uid for dispatch"
                        )
                    })?;
                    demand
                        .dispatch
                        .extend(requirement.dispatch.into_iter().map(|item| (uid, item)));
                }
            }
        } else if matches!(
            artifact.board_application(),
            Some(BoardApplication::RealtimeRelay)
        ) {
            let uid = provider
                .service_uid()
                .context("Realtime relay has no approved service UID")?;
            ensure!(
                uid != 0
                    && uid != u32::MAX
                    && inputs.providers.iter().all(|(other, launch)| {
                        other == id || launch.service_uid() != Some(uid)
                    }),
                "Realtime relay requires a dedicated non-root service UID"
            );
            let report = relay_report(&root, &payload, artifact, provider, uid)?;
            realtime_relay = Some((report, uid));
        } else if matches!(
            artifact.board_application(),
            Some(BoardApplication::Console)
        ) {
            let ProviderLaunch::Arguments {
                arguments,
                service_uid,
                ..
            } = provider
            else {
                anyhow::bail!("Console requires argument configuration");
            };
            let mut command = command(&root, &payload, artifact);
            command
                .arg("check-config")
                .args(arguments.iter().map(|argument| argument.value(&payload)));
            let output =
                probe_output(&mut command, PROBE_TIMEOUT).context("check Console configuration")?;
            let report: ConsoleConfiguration = serde_json::from_slice(&checked(id, output)?)
                .context("read Console configuration qualification")?;
            console = Some((report, *service_uid));
        } else if package.is_s2_host(artifact)? {
            let report: HostConfiguration = read_config_report(
                &root,
                &payload,
                artifact,
                provider,
                ConfigCheck::Provider,
                PROBE_TIMEOUT,
            )?;
            verify_report_digest(id, provider, &report.config_sha256)?;
            let socket = report.s2_bridge_offer.socket_path.clone();
            ensure!(
                bridge_offers
                    .insert(socket.clone(), report.s2_bridge_offer)
                    .is_none(),
                "multiple S2 Hosts offer socket {socket:?}"
            );
        }
    }
    let console_relay =
        console.and_then(|(report, uid)| report.realtime_relay.map(|peer| (peer, uid)));
    match (realtime_relay, console_relay) {
        (Some((offer, relay_uid)), Some((peer, console_uid))) => {
            ensure!(
                offer.socket_path == peer.socket_path,
                "Console Realtime socket differs from the approved relay socket"
            );
            ensure!(
                relay_uid == peer.uid,
                "Console Realtime relay UID differs from the approved relay service UID"
            );
            ensure!(
                console_uid == Some(offer.console_uid),
                "Console service UID differs from the Realtime relay's approved Console UID"
            );
            ensure!(
                offer.protocol == peer.protocol,
                "Console Realtime protocol differs from the approved relay protocol"
            );
        }
        (None, None) => {}
        _ => anyhow::bail!("Console and Realtime relay must both configure the voice endpoint"),
    }
    for requirement in &bridge_requirements {
        let socket = &requirement.socket_path;
        let offer = bridge_offers.get(socket).with_context(|| {
            format!("S2 bridge socket {socket:?} has no matching Board Runtime Host")
        })?;
        ensure!(
            offer == requirement,
            "S2 bridge configuration differs for {socket:?}: Skill requires {requirement:?}, Host offers {offer:?}"
        );
    }
    for offer in bridge_offers.values() {
        ensure!(
            bridge_requirements.contains(offer),
            "S2 Host socket {:?} has no matching Skill Runtime requirement",
            offer.socket_path
        );
    }
    let claims: Vec<_> = required
        .iter()
        .flat_map(|(socket_path, demand)| {
            demand.dispatch.iter().map(|(uid, selection)| Claim {
                socket_path,
                uid: *uid,
                selection,
            })
        })
        .collect();
    let mut available = BTreeMap::new();
    for (artifact, provider) in controls {
        let report = check_config(
            &root,
            &payload,
            artifact,
            provider,
            ConfigCheck::Control(&claims),
            PROBE_TIMEOUT,
        )?;
        let Some(Endpoint {
            socket_path,
            connections,
        }) = control_offer(report, &artifact.id)?
        else {
            continue;
        };
        ensure!(
            available
                .insert(socket_path.clone(), (&artifact.id, connections))
                .is_none(),
            "multiple Board Control Skill endpoints match {socket_path:?}"
        );
    }
    for (socket, demand) in &required {
        let (control, capacity) = available.get(socket).with_context(|| {
            format!("Skill device socket {socket:?} has no matching Board Control Skill endpoint")
        })?;
        let total = demand.connections;
        ensure!(
            total <= capacity.get(),
            "Board Control {control:?} provides {capacity} connections but requires {total} for {socket:?}"
        );
    }
    for (runtime, socket, motion) in motion_reports {
        let (control, _) = available
            .get(&socket)
            .context("missing installed motion endpoint")?;
        ensure!(
            control.as_str() == crate::contract::FLEET_CONTROL,
            "the installed motion must select the approved Fleet Control endpoint"
        );
        motion.check_approvals(&root, inputs, runtime)?;
    }
    Ok(())
}

fn control_offer(report: Configuration, id: &str) -> Result<Option<Endpoint>> {
    ensure!(
        report.control_skill_endpoint_requirements.is_empty()
            && report.s2_bridge_requirements.is_none()
            && report.motion_qualification.is_none(),
        "Board Control {id:?} reported a Skill Runtime requirement"
    );
    if let Some(observation_only) = report.fleet_observation_only {
        ensure!(
            id == FLEET_CONTROL,
            "only Fleet Control can report observation-only qualification"
        );
        if observation_only {
            ensure!(
                report.control_skill_endpoint_offers.is_empty() && report.task_api.is_none(),
                "observation-only Fleet Control reported a control or Task endpoint"
            );
            return Ok(None);
        }
    }
    let [offer] = report
        .control_skill_endpoint_offers
        .try_into()
        .ok()
        .with_context(|| {
            format!("Board Control {id:?} must report one dedicated Skill endpoint")
        })?;
    Ok(Some(offer))
}

fn check_config(
    root: &Path,
    payload: &Path,
    artifact: &Artifact,
    provider: &ProviderLaunch,
    check: ConfigCheck<'_>,
    timeout: Duration,
) -> Result<Configuration> {
    let report: Configuration =
        read_config_report(root, payload, artifact, provider, check, timeout)?;
    verify_report_digest(&artifact.id, provider, &report.config_sha256)?;
    Ok(report)
}

fn skill_report(
    root: &Path,
    package: &Package,
    artifact: &Artifact,
    provider: &ProviderLaunch,
    timeout: Duration,
) -> Result<(Configuration, MotionQualification)> {
    let mut report = check_config(
        root,
        &root.join(PAYLOAD),
        artifact,
        provider,
        ConfigCheck::Provider,
        timeout,
    )?;
    ensure!(
        report.fleet_observation_only.is_none(),
        "Skill Runtime {:?} reported Fleet observation-only qualification",
        artifact.id
    );
    if let Some(task) = &report.task_api {
        ensure!(
            task.socket_path.is_absolute(),
            "Skill Runtime {:?} reported a relative Task socket",
            artifact.id
        );
        ensure!(
            provider
                .service_uid()
                .is_none_or(|uid| !task.principal_uids.contains(&uid)),
            "Skill Runtime {:?} service UID is also a Task principal",
            artifact.id
        );
    }
    let mut motion = report.motion_qualification.take().with_context(|| {
        format!(
            "Skill Runtime {:?} did not report its motion qualification",
            artifact.id
        )
    })?;
    motion.check_report(package)?;
    motion.project_manual_targets(provider)?;
    Ok((report, motion))
}

pub(super) struct ReleaseSkill {
    pub(super) service_uid: u32,
    pub(super) task_socket: PathBuf,
    pub(super) task_callers: BTreeSet<u32>,
    pub(super) release_sha256: String,
    pub(super) modes: BTreeMap<String, String>,
    pub(super) motion_methods: BTreeMap<String, String>,
    pub(super) manual_motion_methods: BTreeSet<String>,
}

pub(super) fn release_skill(root: &Path, inputs: &InstallInputs, id: &str) -> Result<ReleaseSkill> {
    let package = &inputs.manifest.release.board_runtime;
    let artifact = package
        .artifact(id)
        .context("missing installed Skill Runtime")?;
    let provider = inputs
        .providers
        .get(id)
        .context("missing installed Skill configuration")?;
    let service_uid = provider
        .service_uid()
        .context("full release activation requires an approved Skill service UID")?;
    let (report, motion) = skill_report(root, package, artifact, provider, PROBE_TIMEOUT)?;
    let task = report
        .task_api
        .context("full release activation requires the Skill Task endpoint and principals")?;
    let mut modes = BTreeMap::new();
    let mut motion_methods = BTreeMap::new();
    let mut manual_motion_methods = BTreeSet::new();
    for entry in motion.entries {
        let method = motion
            .task_methods
            .iter()
            .find(|method| method.contract_id == entry.id)
            .context("missing approved motion method")?;
        let step = method
            .direct_step()
            .context("missing approved motion step")?;
        if method.manual_authorization_ms.is_some() {
            manual_motion_methods.insert(entry.id.clone());
        }
        motion_methods.insert(entry.id, method.version.clone());
        let dispatch = entry
            .bindings
            .into_iter()
            .find(|binding| binding.binding_id == step.binding_id)
            .context("missing approved motion binding")?
            .dispatch;
        if let Some(binding) = modes.insert(dispatch.mode, dispatch.run_binding.clone()) {
            ensure!(
                binding == dispatch.run_binding,
                "one Fleet mode selects multiple run bindings"
            );
        }
    }
    Ok(ReleaseSkill {
        service_uid,
        task_socket: task.socket_path,
        task_callers: task.principal_uids,
        release_sha256: motion.library_sha256,
        modes,
        motion_methods,
        manual_motion_methods,
    })
}

impl MotionQualification {
    fn check_approvals(
        &self,
        root: &Path,
        inputs: &InstallInputs,
        runtime: &Artifact,
    ) -> Result<()> {
        if self.entries.is_empty() {
            return Ok(());
        }
        let release = &inputs.manifest.release;
        let package = &release.board_runtime;
        let fleet = package
            .artifact(crate::contract::FLEET_CONTROL)
            .context("missing Fleet Control for the installed motion")?;
        let installed_runtime = runtime_artifact(runtime)?;
        let sdk = release.sdks.robot_control_sdk()?;
        let sdk_commit = sdk
            .source_commit()
            .context("missing Control SDK source commit")?;
        let scene = inputs
            .motion_scene_sha256
            .as_ref()
            .context("missing approved Board motion scene")?;
        let mut motions = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            let method = self
                .task_methods
                .iter()
                .find(|method| method.contract_id == entry.id)
                .context("missing installed motion method after coverage check")?;
            let step = method
                .direct_step()
                .context("missing approved motion step")?;
            let selected = entry
                .bindings
                .iter()
                .find(|binding| binding.binding_id == step.binding_id)
                .context("missing installed motion binding after coverage check")?;
            let (control, policy) = loaded_policy(root, inputs, &selected.dispatch)?;
            let mut selection = json!({
                "method_id": method.contract_id,
                "method_version": method.version,
                "binding_id": selected.binding_id,
                "control": control,
                "control_sdk": {"source_commit": sdk_commit, "sha256": sdk.sha256},
                "evidence_source": selected.evidence_source,
                "motion_basis": selected.motion_basis,
                "resources": selected.dispatch.resources,
                "scene_sha256": scene,
                "skill_runtime": installed_runtime,
            });
            if let Some(grid) = policy.transition_grid {
                selection["transition_grid"] = grid;
            }
            motions.push(json!({
                "report": root.join(&entry.report),
                "selection": selection,
                "grid": policy.tracking_grid,
                "receipt_capacity": policy.receipt_capacity,
            }));
        }
        let payload = root.join(PAYLOAD);
        let evidence_assets: Vec<_> = package
            .artifacts
            .iter()
            .filter(|asset| !asset.executable && asset.config_version.is_none())
            .map(|asset| json!({"sha256": asset.build.sha256, "path": payload.join(asset.path())}))
            .collect();
        let mut input = tempfile::tempfile()?;
        serde_json::to_writer(
            &mut input,
            &json!({
                "library": root.join(&self.library),
                "library_sha256": self.library_sha256,
                "task_methods": self.task_methods,
                "motions": motions,
                "evidence_assets": evidence_assets,
            }),
        )?;
        input.rewind()?;
        let mut probe = command(root, &payload, fleet);
        probe.arg("check-motion-evidence").stdin(input);
        let reply: CheckedMotion = serde_json::from_slice(&checked(
            &fleet.id,
            probe_output(&mut probe, PROBE_TIMEOUT)?,
        )?)?;
        ensure!(
            !reply.bounded_motion,
            "Board motion requires Board qualification"
        );
        Ok(())
    }

    fn project_manual_targets(&mut self, provider: &ProviderLaunch) -> Result<()> {
        let needs_targets = |method: &TaskMethod| {
            method.manual_authorization_ms.is_some()
                && method
                    .direct_step()
                    .is_some_and(|step| step.allowed_targets.is_none())
        };
        if !self.task_methods.iter().any(needs_targets) {
            return Ok(());
        }
        let configured: ConfiguredMethods = serde_json::from_slice(
            provider
                .config()
                .context("missing installed Skill configuration")?,
        )?;
        for method in self
            .task_methods
            .iter_mut()
            .filter(|method| needs_targets(method))
        {
            let [step] = method.steps.as_mut_slice() else {
                unreachable!("a manual method has one direct step");
            };
            let candidate = |configured: &&TaskMethod| {
                configured.contract_id == method.contract_id
                    && configured.version == method.version
                    && configured.manual_authorization_ms == method.manual_authorization_ms
            };
            let mut matches = configured.task_methods.iter().filter(candidate);
            let configured_step = matches
                .next()
                .filter(|_| matches.next().is_none())
                .and_then(TaskMethod::direct_step)
                .filter(|configured| configured.binding_id == step.binding_id)
                .context("missing installed target for the reported manual method")?;
            step.allowed_targets = Some(
                configured_step
                    .allowed_targets
                    .clone()
                    .context("missing approved manual method targets")?,
            );
        }
        Ok(())
    }

    fn check_report(&self, package: &Package) -> Result<()> {
        let library = pinned_motion_asset(package, &self.library)?;
        ensure!(
            library.build.sha256 == self.library_sha256,
            "Skill motion qualification library differs from the installed asset"
        );
        let mut entries = BTreeMap::new();
        for entry in &self.entries {
            ensure!(
                entries.insert(entry.id.as_str(), entry).is_none(),
                "duplicate enabled motion entry {:?}",
                entry.id
            );
            pinned_motion_asset(package, &entry.report)?;
        }
        if entries.is_empty() {
            ensure!(
                self.task_methods.iter().all(|method| method
                    .other
                    .get("locomotion_session")
                    .is_none_or(|value| value == false)),
                "Grouped locomotion methods are not supported"
            );
        }
        Ok(())
    }
}

fn loaded_policy(
    root: &Path,
    inputs: &InstallInputs,
    dispatch: &Dispatch,
) -> Result<(Value, LoadedPolicy)> {
    let id = crate::contract::FLEET_CONTROL;
    let package = &inputs.manifest.release.board_runtime;
    let fleet = package
        .artifact(id)
        .context("missing Fleet Control for the installed motion")?;
    ensure!(
        matches!(
            inputs.providers.get(id),
            Some(ProviderLaunch::File { entry: None, .. })
        ),
        "motion qualification requires a native Fleet configuration"
    );
    let mut probe = command(root, &root.join(PAYLOAD), fleet);
    probe
        .args(["check-policy", "--config"])
        .arg(root.join(CONFIG).join(config_name(id)))
        .args(["--mode", dispatch.mode.as_str()]);
    let report: LoadedPolicy =
        serde_json::from_slice(&checked(id, probe_output(&mut probe, PROBE_TIMEOUT)?)?)
            .context("read installed Fleet motion policy")?;
    ensure!(
        report.binding == dispatch.run_binding && report.mode == dispatch.mode,
        "Fleet did not check the motion binding and mode selected by Skill"
    );
    ensure_hex(&report.motion_protection_sha256, 64)
        .context("invalid Fleet motion protection SHA-256")?;
    let model = pinned_motion_asset(package, &report.assets.model)?;
    let manifest = pinned_motion_asset(package, &report.assets.manifest)?;
    let inference_runtime = pinned_motion_asset(package, &report.assets.runtime)?;
    ensure!(
        inference_runtime.build.sha256 == report.runtime_sha256,
        "Fleet ONNX Runtime identity differs from the installed asset"
    );
    let manifest_path = root.join(&report.assets.manifest);
    let identity: PolicyManifest = parse(&manifest_path, &read(&manifest_path)?)?;
    ensure!(
        model.build.sha256 == report.model_sha256 && identity.sha256 == report.model_sha256,
        "Fleet policy model identity differs from the approved assets"
    );
    let (direction, reference_sha256) = match (&report.assets.transition, &report.transition_grid) {
        (Some(transition), Some(_)) => {
            let reference = pinned_motion_asset(package, &transition.reference)?;
            (
                Some(transition.direction.clone()),
                Some(reference.build.sha256.clone()),
            )
        }
        (None, None) => (None, None),
        _ => anyhow::bail!("incomplete Fleet transition qualification"),
    };
    let mut selection = json!({
        "artifact": runtime_artifact(fleet)?,
        "motion_protection_sha256": report.motion_protection_sha256,
        "mode": report.mode,
        "model_sha256": model.build.sha256,
        "manifest_sha256": manifest.build.sha256,
        "contract": identity.contract,
    });
    if let (Some(direction), Some(reference)) = (direction, reference_sha256) {
        selection["direction"] = json!(direction);
        selection["reference_sha256"] = json!(reference);
    }
    Ok((selection, report))
}

fn runtime_artifact(artifact: &Artifact) -> Result<Value> {
    let target = artifact
        .build
        .platform()
        .with_context(|| format!("missing installed platform for {:?}", artifact.id))?;
    Ok(json!({"target": target, "sha256": artifact.build.sha256}))
}

fn pinned_motion_asset<'a>(package: &'a Package, path: &Path) -> Result<&'a Artifact> {
    let member = path
        .strip_prefix(PAYLOAD)
        .context("motion qualification asset must be relative to the installed payload")?;
    package
        .artifacts
        .iter()
        .find(|artifact| {
            !artifact.executable && artifact.config_version.is_none() && artifact.path() == member
        })
        .with_context(|| format!("motion qualification selected an unlocked asset {path:?}"))
}

pub(super) fn ensure_motion_policy_replacement_allowed(
    root: &Path,
    inputs: &InstallInputs,
    binding: &str,
    mode: &str,
    deadline: Option<NonZeroU64>,
) -> Result<()> {
    let timeout = deadline.map_or(PROBE_TIMEOUT, |seconds| Duration::from_secs(seconds.get()));
    let package = &inputs.manifest.release.board_runtime;
    for artifact in package
        .artifacts
        .iter()
        .filter(|artifact| artifact.is_skill_provider())
    {
        let provider = inputs
            .providers
            .get(&artifact.id)
            .context("missing installed Skill configuration")?;
        let (_, motion) = skill_report(root, package, artifact, provider, timeout)?;
        if motion
            .entries
            .into_iter()
            .flat_map(|entry| entry.bindings)
            .any(|item| item.dispatch.run_binding == binding && item.dispatch.mode == mode)
        {
            anyhow::bail!(
                "cannot replace the policy for mode {mode:?} in binding {binding:?}: \
                 an enabled motion skill uses this mode; approve a new installation with matching verification"
            );
        }
    }
    Ok(())
}

fn verify_report_digest(id: &str, provider: &ProviderLaunch, digest: &str) -> Result<()> {
    let bytes = provider
        .config()
        .context("missing provider configuration")?;
    ensure!(
        digest == sha256(bytes),
        "configuration qualification used different bytes for {id:?}"
    );
    Ok(())
}

fn read_config_report<T: serde::de::DeserializeOwned>(
    root: &Path,
    payload: &Path,
    artifact: &Artifact,
    provider: &ProviderLaunch,
    check: ConfigCheck<'_>,
    timeout: Duration,
) -> Result<T> {
    let id = &artifact.id;
    let ProviderLaunch::File { entry, .. } = provider else {
        anyhow::bail!("missing file configuration for {id:?}");
    };
    let mut command = command(root, payload, artifact);
    command
        .args(entry.iter().map(|path| payload.join(path)))
        .args(["check-config", "--config"])
        .arg(root.join(CONFIG).join(config_name(id)));
    match check {
        ConfigCheck::Provider => {}
        ConfigCheck::ServiceUid(uid) => {
            command.arg("--service-uid").arg(uid.to_string());
        }
        ConfigCheck::Control(claims) => {
            let mut input = tempfile::tempfile()?;
            serde_json::to_writer(&mut input, claims)?;
            input.rewind()?;
            command.arg("--skill-dispatch-stdin").stdin(input);
        }
    }
    let output = probe_output(&mut command, timeout)
        .with_context(|| format!("check configuration for {id:?}"))?;
    serde_json::from_slice(&checked(id, output)?)
        .with_context(|| format!("read configuration qualification from {id:?}"))
}

fn relay_report(
    root: &Path,
    payload: &Path,
    artifact: &Artifact,
    provider: &ProviderLaunch,
    uid: u32,
) -> Result<RelayConfiguration> {
    let report: RelayConfiguration = read_config_report(
        root,
        payload,
        artifact,
        provider,
        ConfigCheck::ServiceUid(uid),
        PROBE_TIMEOUT,
    )?;
    verify_report_digest(&artifact.id, provider, &report.config_sha256)?;
    ensure!(
        report.protocol == REALTIME_RELAY_WIRE,
        "Realtime relay protocol differs from its approved build record"
    );
    Ok(report)
}

pub(super) fn release_listener(root: &Path, inputs: &InstallInputs, id: &str) -> Result<PathBuf> {
    let provider = inputs
        .providers
        .get(id)
        .context("missing installed provider")?;
    let socket = if let ProviderLaunch::Media(media) = provider {
        let mut sockets = media
            .arguments
            .windows(2)
            .filter(|pair| pair[0] == "--socket");
        let pair = sockets
            .next()
            .context("media instance has no approved socket")?;
        ensure!(
            sockets.next().is_none(),
            "media instance has multiple socket arguments"
        );
        PathBuf::from(&pair[1])
    } else {
        let package = &inputs.manifest.release.board_runtime;
        let artifact = package.artifact(id).context("missing installed artifact")?;
        let payload = root.join(PAYLOAD);
        if matches!(
            artifact.board_application(),
            Some(BoardApplication::RealtimeRelay)
        ) {
            let uid = provider
                .service_uid()
                .context("Realtime relay has no approved service UID")?;
            relay_report(root, &payload, artifact, provider, uid)?.socket_path
        } else {
            ensure!(
                package.is_s2_host(artifact)?,
                "provider {id:?} has no listener projection"
            );
            let report: HostConfiguration = read_config_report(
                root,
                &payload,
                artifact,
                provider,
                ConfigCheck::Provider,
                PROBE_TIMEOUT,
            )?;
            verify_report_digest(id, provider, &report.config_sha256)?;
            report.s2_bridge_offer.socket_path
        }
    };
    ensure!(
        socket.is_absolute(),
        "provider {id:?} requires an absolute listener path"
    );
    Ok(socket)
}

fn check_media(root: &Path, id: &str, media: &MediaLaunch) -> Result<()> {
    let mut arguments = media.arguments.iter().map(String::as_str);
    if matches!(media.kind, MediaProvider::Camera) {
        ensure!(
            arguments.next() == Some("serve"),
            "camera instance {id:?} requires the serve entry"
        );
    }
    let mut command = media_command(root, media);
    command
        .stdin(Stdio::null())
        .arg("check-config")
        .args(arguments);
    let output = probe_output(&mut command, PROBE_TIMEOUT)
        .with_context(|| format!("check configuration for {id:?}"))?;
    let report = checked(id, output)?;
    ensure!(
        report.strip_suffix(b"\n") == Some(media.kind.version().as_bytes()),
        "media instance {id:?} reported a different configuration version"
    );
    Ok(())
}

fn command(root: &Path, payload: &Path, artifact: &Artifact) -> Command {
    let mut command = Command::new(payload.join(artifact.path()));
    command.current_dir(root).stdin(Stdio::null());
    command
}

fn checked(id: &str, output: Output) -> Result<Vec<u8>> {
    ensure!(
        output.status.success(),
        "configuration qualification for {id:?} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::GIMBAL_CONTROL;

    fn control_report(offers: Value, observation_only: Option<bool>) -> Configuration {
        let mut report = json!({
            "config_sha256": "unused",
            "control_skill_endpoint_requirements": [],
            "control_skill_endpoint_offers": offers,
        });
        if let Some(observation_only) = observation_only {
            report["fleet_observation_only"] = json!(observation_only);
        }
        serde_json::from_value(report).unwrap()
    }

    #[test]
    fn only_explicit_observation_only_fleet_can_omit_its_skill_endpoint() -> Result<()> {
        assert!(control_offer(control_report(json!([]), Some(true)), FLEET_CONTROL)?.is_none());
        assert!(control_offer(control_report(json!([]), None), FLEET_CONTROL).is_err());
        assert!(control_offer(control_report(json!([]), Some(false)), FLEET_CONTROL).is_err());
        assert!(control_offer(control_report(json!([]), Some(true)), GIMBAL_CONTROL).is_err());
        Ok(())
    }

    #[test]
    fn only_writable_control_registers_a_skill_endpoint() -> Result<()> {
        let offers = json!([{"socket_path": "/run/skill.sock", "connections": 2}]);
        assert!(control_offer(control_report(offers.clone(), Some(true)), FLEET_CONTROL).is_err());
        for role in [FLEET_CONTROL, GIMBAL_CONTROL] {
            let offer = control_offer(control_report(offers.clone(), None), role)?.unwrap();
            assert_eq!(offer.socket_path, Path::new("/run/skill.sock"));
            assert_eq!(offer.connections.get(), 2);
        }
        Ok(())
    }
}

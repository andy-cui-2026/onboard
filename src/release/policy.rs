// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

mod release_change;

use release_change::ReleaseChange;
pub(super) use release_change::ReleaseProgress;
pub use release_change::deploy_release;

use std::num::NonZeroU64;
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt, process::CommandExt};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::bail;
use rustix::fs::{FlockOperation, Gid, Mode, OFlags, Uid, fchown, flock, open};
use serde::de::IgnoredAny;
use serde_json::json;

use super::process::{PROBE_TIMEOUT, ProbeTimeout, probe_output, probe_output_until};
use super::*;
use crate::contract::{
    ATTITUDE, BoardApplication, Build, CONSOLE, FLEET_CONTROL as CONTROL, GIMBAL_CONTROL,
    PolicyAsset, RECORDER,
};
use crate::profile::{AttitudeSource, Segment, ServiceManager};
const SYSTEMD: &str = "org.freedesktop.systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
const SYSTEMCTL: &str = "/usr/bin/systemctl";
const BUSCTL: &str = "/usr/bin/busctl";
const RUNUSER: &str = "/usr/sbin/runuser";
const ID: &str = "/usr/bin/id";
const MODPROBE: &str = "/usr/sbin/modprobe";
const BMI088_PREPARE: &str = "/usr/lib/mimic/prepare-bmi088-iio";

type UnitCommand = (
    PathBuf,
    Vec<String>,
    bool,
    IgnoredAny,
    IgnoredAny,
    IgnoredAny,
    IgnoredAny,
    IgnoredAny,
    IgnoredAny,
    IgnoredAny,
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    schema_version: u32,
    activation: PathBuf,
    installations: PathBuf,
    supervisor_user: Option<String>,
    operator_user: Option<String>,
    probe_timeout_seconds: NonZeroU64,
    task_probe_user: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct PolicyStatus {
    binding: String,
    mode: String,
    model_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PolicySelection {
    binding: String,
    mode: String,
    control_socket: PathBuf,
    runtime: PathBuf,
    model: SelectedAsset,
    manifest: SelectedAsset,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectedAsset {
    path: PathBuf,
    field: Vec<Segment>,
}

#[derive(Deserialize)]
struct ManagedStatus {
    binding: String,
    state: String,
    body_feedback_available: Option<bool>,
}

fn wait_for_body_feedback(
    deadline: Instant,
    readers: &[&str],
    mut status: impl FnMut(&str, Instant) -> Result<ManagedStatus>,
) -> Result<()> {
    loop {
        ensure!(
            Instant::now() < deadline,
            "Board Control body feedback readiness deadline elapsed"
        );
        let mut available = true;
        for reader in readers {
            available &= status(reader, deadline)?.body_feedback_available == Some(true);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "Board Control body feedback readiness deadline elapsed"
        );
        if available {
            return Ok(());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

struct Deployment<'a> {
    target: &'a Target,
    services: &'a Services,
    policy: Option<(&'a str, &'a str)>,
    release: Option<&'a ReleaseChange>,
}

struct Service {
    unit: String,
    artifact: String,
    role: ServiceRole,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum ServiceRole {
    Fleet,
    Attitude,
    Gimbal,
    Media,
    S2,
    Recorder,
    RealtimeRelay,
    Skill,
    Console,
}

struct Services {
    manager: ServiceManager,
    control: Service,
    skills: Vec<Service>,
    console: Option<Service>,
    peripherals: Vec<Service>,
}

fn lock_target(target: &str) -> Result<(Target, rustix::fd::OwnedFd)> {
    ensure!(
        !target.is_empty()
            && target
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            && !matches!(target, "." | ".."),
        "invalid deployment target name"
    );
    let targets = std::env::var_os("ONBOARD_POLICY_TARGET_DIRECTORY")
        .map(PathBuf::from)
        .context("ONBOARD_POLICY_TARGET_DIRECTORY is required")?;
    ensure!(
        targets.is_absolute(),
        "policy target directory must be absolute"
    );
    let target_path = targets.join(format!("{target}.json"));
    let settings: Target = parse(&target_path, &read(&target_path)?)?;
    settings.validate()?;
    let parent = settings
        .activation
        .parent()
        .context("activation requires a parent")?;
    let mut lock_name = settings
        .activation
        .file_name()
        .context("activation requires a filename")?
        .to_os_string();
    lock_name.push(".lock");
    let lock = open(
        parent.join(lock_name),
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    ensure!(
        File::from(lock.try_clone()?).metadata()?.is_file(),
        "activation lock is not a regular file"
    );
    flock(&lock, FlockOperation::NonBlockingLockExclusive)
        .context("a policy deployment already holds this activation lock")?;
    Ok((settings, lock))
}

pub fn deploy(export: &Path, target: &str, mode: &str) -> Result<()> {
    let (settings, _lock) = lock_target(target)?;
    let parent = settings
        .activation
        .parent()
        .context("activation requires a parent")?;
    let deadline = Some(settings.probe_timeout_seconds);
    let old = Launch::read(&settings.activation)?;
    if let Some(pending) = &old.pending_policy {
        ensure!(
            Some(mode) == pending.mode.as_deref(),
            "deployment mode differs from the pending policy request"
        );
    }

    verify_members(
        export,
        ["manifest.json".into(), "model.onnx".into()].into_iter(),
    )?;
    let installed = verify_installation(&old)?;
    let VerifiedInstallation {
        root: old_root,
        inputs,
    } = &installed;
    let services = settings.services(inputs)?;
    ensure!(
        services.console.is_none() && services.peripherals.is_empty(),
        "managed release providers must be switched with their full release"
    );
    let stage = old.pending_policy.as_ref().map(|pending| pending.stage);
    services.confirm_current(old_root, inputs, stage)?;
    if let Some(pending) = &old.pending_policy {
        let selection = verify_pending(&old, old_root, inputs, deadline)?
            .context("missing pending policy selection")?;
        let counterpart = verify_installation(&pending.counterpart)?;
        ensure!(
            counterpart.inputs.policy_services == inputs.policy_services,
            "pending installations have different policy service members"
        );
        // A restore retains the failed replacement as its request identity.
        let replacement_selected = (pending.stage == PolicyStage::Starting)
            == (pending.transfer == PolicyTransfer::Replace);
        let counterpart_policy;
        let (replacement, policy) = if replacement_selected {
            (&installed, &selection)
        } else {
            counterpart_policy =
                describe_policy(&counterpart.root, &counterpart.inputs, mode, deadline)?;
            (&counterpart, &counterpart_policy)
        };
        let model = Hashed::new(regular_file(&export.join("model.onnx"))?).finish()?;
        let manifest = Hashed::new(regular_file(&export.join("manifest.json"))?).finish()?;
        ensure!(
            pinned_policy_sha256(&replacement.inputs, &policy.model.path, None)? == model
                && pinned_policy_sha256(&replacement.inputs, &policy.manifest.path, None)?
                    == manifest,
            "model or manifest differs from the pending policy request"
        );
        Deployment {
            target: &settings,
            services: &services,
            policy: Some((mode, &selection.binding)),
            release: None,
        }
        .resume(&old, &installed, parent)?;
        let recovered = Launch::read(&settings.activation)?;
        if pending.transfer == PolicyTransfer::Restore {
            bail!(
                "policy activation failed; restored the original installation {}",
                recovered.installation.display()
            );
        }
        return print_result(&recovered, mode, &model, false);
    }
    let scratch = tempfile::Builder::new()
        .prefix(".policy-")
        .tempdir_in(&settings.installations)?;
    let inputs_dir = scratch.path().join("import");
    fs::create_dir(&inputs_dir)?;
    let sources = ["model.onnx", "manifest.json"].map(|name| inputs_dir.join(name));
    let mut digests = [String::new(), String::new()];
    for (i, name) in ["model.onnx", "manifest.json"].into_iter().enumerate() {
        let mut file = Hashed::new(regular_file(&export.join(name))?);
        io::copy(&mut file, &mut File::create_new(&sources[i])?)?;
        digests[i] = file.sha256();
    }
    let selection = describe_policy(old_root, inputs, mode, deadline)?;
    let binding = &selection.binding;
    let deployment = Deployment {
        target: &settings,
        services: &services,
        policy: Some((mode, binding)),
        release: None,
    };
    let pinned = &inputs.manifest.release.board_runtime;
    let existing = digests.each_ref().map(|digest| {
        pinned
            .artifacts
            .iter()
            .find(|asset| {
                !asset.executable && asset.config_version.is_none() && &asset.build.sha256 == digest
            })
            .map(|asset| asset.id.clone())
    });
    let ids = [
        existing[0]
            .clone()
            .unwrap_or_else(|| format!("policy-model-{}", &digests[0][..48])),
        existing[1]
            .clone()
            .unwrap_or_else(|| format!("policy-manifest-{}", &digests[1][..48])),
    ];
    let mut profile: Profile = parse(&old_root.join(PROFILE), &inputs.profile_bytes)?;
    let previous = profile.replace_asset_paths(
        CONTROL,
        [&selection.model.field, &selection.manifest.field],
        [&ids[0], &ids[1]],
    )?;
    let old_model = pinned_policy_sha256(inputs, &selection.model.path, Some(&previous[0]))?;
    let old_manifest = pinned_policy_sha256(inputs, &selection.manifest.path, Some(&previous[1]))?;
    let unchanged = [old_model, old_manifest] == [&digests[0], &digests[1]];
    let old_model = old_model.to_owned();
    let runtime = &selection.runtime;
    let runtime_sha256 = pinned_policy_sha256(inputs, runtime, None)?.to_owned();
    if unchanged {
        deployment.ensure_control(&old)?;
        let status = deployment.manage_provider(&installed, CONTROL, "status")?;
        ensure!(
            matches!(status.state.as_str(), "Standby" | "Controlling"),
            "existing Control selection reports {}",
            status.state
        );
        deployment.query(&installed, &selection, &digests[0])?;
        deployment.confirm_body_feedback(&installed)?;
        deployment.start_skill(&installed)?;
        return print_result(&old, mode, &digests[0], false);
    }
    ensure_policy_replacement_allowed(old_root, inputs, &selection, deadline)?;
    let mut candidate: Manifest = parse(&old_root.join(MANIFEST), &inputs.manifest_bytes)?;
    let package = &mut candidate.release.board_runtime;
    // Provider settings may also reference approved assets by installed path.
    for (i, asset) in [PolicyAsset::Model, PolicyAsset::Manifest]
        .into_iter()
        .enumerate()
    {
        if existing[i].is_none() {
            ensure!(
                package.artifact(&ids[i]).is_none(),
                "policy asset ID conflicts with an installed artifact"
            );
            package.artifacts.push(Artifact::imported_policy(
                ids[i].clone(),
                Build::imported_policy(asset, digests[i].clone(), old.profile_sha256.clone()),
            ));
        }
    }
    let layout = scratch.path().join("layout");
    let runtime_in_layout = layout.join(runtime);
    fs::create_dir_all(
        runtime_in_layout
            .parent()
            .context("runtime path lacks a parent")?,
    )?;
    let mut installed_runtime = Hashed::new(regular_file(&old_root.join(runtime))?);
    io::copy(
        &mut installed_runtime,
        &mut File::create_new(&runtime_in_layout)?,
    )?;
    ensure!(
        installed_runtime.sha256() == runtime_sha256,
        "installed Walk runtime digest changed before preflight"
    );
    for (id, source) in ids.iter().zip(&sources) {
        let asset = package
            .artifact(id)
            .context("missing selected policy asset")?;
        let path = layout.join(PAYLOAD).join(asset.path());
        fs::create_dir_all(path.parent().context("policy asset path lacks a parent")?)?;
        fs::hard_link(source, &path)?;
    }
    let profile_bytes = serde_json::to_vec_pretty(&profile)?;
    let (effective, _) = profile.provider_inputs(&candidate.release, Path::new(PAYLOAD))?;
    let config = layout.join(config_name(CONTROL));
    write(
        &config,
        effective
            .get(CONTROL)
            .and_then(ProviderLaunch::config)
            .context("missing effective Control configuration")?,
    )?;
    let executable = inputs
        .manifest
        .release
        .board_runtime
        .artifact(CONTROL)
        .context("missing installed Board Control")?;
    let control_program = old_root.join(PAYLOAD).join(executable.path());
    let mut check = Command::new(control_program);
    check
        .current_dir(&layout)
        .args(["check-policy", "--config"])
        .arg(&config)
        .args(["--mode", mode]);
    let check = run_probe(&mut check, deadline)?;
    let policy: PolicyStatus = response(check, "Board Control policy preflight")?;
    ensure!(
        &policy.binding == binding && policy.mode == mode && policy.model_sha256 == digests[0],
        "Board Control preflight returned a different binding, mode or model"
    );
    let proof = serde_json::to_vec_pretty(&json!({
        "policy": policy, "manifest_sha256": digests[1], "parent_profile_sha256": old.profile_sha256,
        "parent_manifest_sha256": old.manifest_sha256, "control_sha256": executable.build.sha256,
    }))?;
    let proof_sha = sha256(&proof);
    for artifact in &mut candidate.release.board_runtime.artifacts {
        if let Some(i) = ids.iter().position(|id| id == &artifact.id)
            && existing[i].is_none()
        {
            let asset = [PolicyAsset::Model, PolicyAsset::Manifest][i];
            artifact.build = Build::imported_policy(asset, digests[i].clone(), proof_sha.clone());
        }
    }
    let next = stage_release(
        &settings,
        candidate,
        scratch.path(),
        |artifact| match ids.iter().position(|id| id == &artifact.id) {
            Some(index) => sources[index].clone(),
            None => old_root.join(PAYLOAD).join(artifact.path()),
        },
        &profile_bytes,
        &proof,
    )?;
    deployment.ensure_control(&old)?;
    deployment.query(&installed, &selection, &old_model)?;
    deployment.switch(&old, &installed, &next, parent, &old_model, &digests[0])?;
    print_result(&next, mode, &digests[0], true)
}

pub(super) fn verify_pending(
    launch: &Launch,
    root: &Path,
    inputs: &InstallInputs,
    deadline: Option<NonZeroU64>,
) -> Result<Option<PolicySelection>> {
    let Some(pending) = &launch.pending_policy else {
        return Ok(None);
    };
    let Some(mode) = pending.mode.as_deref() else {
        return Ok(None);
    };
    let selection = describe_policy(root, inputs, mode, deadline)?;
    ensure!(
        Some(pinned_policy_sha256(inputs, &selection.model.path, None)?)
            == pending.model_sha256.as_deref(),
        "pending model identity differs from the installed Control selection"
    );
    pinned_policy_sha256(inputs, &selection.manifest.path, None)?;
    pinned_policy_sha256(inputs, &selection.runtime, None)?;
    if pending.stage.permits_control_launch() {
        ensure_policy_replacement_allowed(root, inputs, &selection, deadline)?;
    }
    Ok(Some(selection))
}

fn pinned_policy_sha256<'a>(
    inputs: &'a InstallInputs,
    path: &Path,
    id: Option<&str>,
) -> Result<&'a str> {
    let artifact = inputs
        .manifest
        .release
        .board_runtime
        .artifacts
        .iter()
        .find(|item| {
            id.is_none_or(|id| item.id == id)
                && !item.executable
                && item.config_version.is_none()
                && Path::new(PAYLOAD).join(item.path()) == path
        })
        .context("Board Control selected a policy path outside the approved assets")?;
    Ok(&artifact.build.sha256)
}

fn run_probe(command: &mut Command, deadline: Option<NonZeroU64>) -> Result<Output> {
    let timeout = deadline.map_or(PROBE_TIMEOUT, |seconds| Duration::from_secs(seconds.get()));
    let program = command.get_program().to_owned();
    probe_output(command.stdin(Stdio::null()), timeout)
        .with_context(|| format!("run probe {}", Path::new(&program).display()))
}

fn host_command(path: &str, name: &str) -> Result<Command> {
    let path = Path::new(path);
    ensure!(path.is_absolute(), "{name} path must be absolute");
    let executable = path
        .canonicalize()
        .with_context(|| format!("cannot resolve host {name} at {path:?}"))?;
    let metadata = fs::symlink_metadata(&executable)
        .with_context(|| format!("cannot inspect host {name} at {executable:?}"))?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == 0
            && metadata.mode() & 0o022 == 0
            && metadata.mode() & 0o111 != 0,
        "host {name} at {executable:?} must be a root-owned regular executable writable only by root"
    );
    let mut command = Command::new(executable);
    // Multi-call executables dispatch on the name provided by the system alias.
    command.arg0(path);
    Ok(command)
}

pub(super) fn prepare_attitude(provider: &ProviderLaunch) -> Result<()> {
    let arguments = provider
        .iio_preparation()
        .context("no approved BMI088 IIO preparation")?;
    ensure!(
        rustix::process::geteuid().is_root(),
        "BMI088 IIO preparation requires root"
    );
    let mut module = host_command(MODPROBE, "modprobe")?;
    module.arg("iio-trig-hrtimer");
    let mut prepare = host_command(BMI088_PREPARE, "BMI088 preparation")?;
    prepare.args(arguments);
    for (step, mut command) in [
        ("load IIO hrtimer", module),
        ("prepare BMI088 IIO", prepare),
    ] {
        let status = command
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin")
            .stdin(Stdio::null())
            .status()
            .with_context(|| step)?;
        ensure!(status.success(), "{step} failed: {status}");
    }
    Ok(())
}

fn offline_probe(root: &Path, inputs: &InstallInputs, id: &str, action: &str) -> Result<Command> {
    let artifact = inputs
        .manifest
        .release
        .board_runtime
        .artifact(id)
        .context("missing probe artifact")?;
    ensure!(
        artifact.executable
            && matches!(
                inputs.providers.get(id),
                Some(ProviderLaunch::File { entry: None, .. })
            ),
        "installed provider {id:?} does not have a native file configuration for {action}"
    );
    let mut command = Command::new(root.join(PAYLOAD).join(artifact.path()));
    command
        .current_dir(root)
        .args([action, "--config"])
        .arg(root.join(CONFIG).join(config_name(id)))
        .stdin(Stdio::null());
    Ok(command)
}

fn describe_policy(
    root: &Path,
    inputs: &InstallInputs,
    mode: &str,
    deadline: Option<NonZeroU64>,
) -> Result<PolicySelection> {
    let mut command = offline_probe(root, inputs, CONTROL, "describe-policy")?;
    command.args(["--mode", mode]);
    let output = run_probe(&mut command, deadline)
        .context("read installed Board Control policy selection")?;
    let selection: PolicySelection = response(output, "installed Board Control policy selection")?;
    ensure!(
        selection.mode == mode && !selection.binding.is_empty(),
        "Board Control returned a different policy selection"
    );
    ensure!(
        selection.control_socket.is_absolute(),
        "Control socket must be absolute"
    );
    Ok(selection)
}

fn ensure_policy_replacement_allowed(
    root: &Path,
    inputs: &InstallInputs,
    selected: &PolicySelection,
    deadline: Option<NonZeroU64>,
) -> Result<()> {
    let PolicySelection { binding, mode, .. } = selected;
    qualification::ensure_motion_policy_replacement_allowed(root, inputs, binding, mode, deadline)
}

fn stage_release(
    target: &Target,
    mut manifest: Manifest,
    scratch: &Path,
    source_path: impl Fn(&Artifact) -> PathBuf,
    profile: &[u8],
    proof: &[u8],
) -> Result<Launch> {
    let records = serde_json::to_vec_pretty(&BuildRecords::from_release(&manifest.release)?)?;
    manifest.build_records_sha256 = sha256(&records);
    let board_tar = scratch.join(BOARD_ARCHIVE);
    manifest.archive_sha256 =
        build_archive(&manifest.release.board_runtime, &board_tar, source_path)?;
    manifest.validate()?;
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    let manifest_sha256 = sha256(&manifest_bytes);
    let profile_sha256 = sha256(profile);
    let generation = target
        .installations
        .join(format!("{manifest_sha256}-{profile_sha256}"));
    let installation = generation.join("board");
    let launch = Launch::new(installation, manifest_sha256, profile_sha256);
    if !generation.exists() {
        publish(&generation, |root| {
            let manifest_path = root.join(MANIFEST);
            let profile_path = root.join(PROFILE);
            write(&manifest_path, &manifest_bytes)?;
            write(&profile_path, profile)?;
            write(&root.join("build-records.json"), &records)?;
            write(&root.join("policy-check.json"), proof)?;
            let archive = root.join(BOARD_ARCHIVE);
            fs::rename(board_tar, &archive)?;
            File::open(&archive)?.sync_all()?;
            let prepared = read_inputs(&manifest_path, &profile_path, None)?;
            install_prepared(&prepared, &archive, &root.join("board"))
        })?;
    }
    verify_installation(&launch)?;
    Ok(launch)
}

fn opposite_selection(current: &Launch) -> Result<Launch> {
    let pending = current
        .pending_policy
        .as_ref()
        .context("missing pending policy selection")?;
    let mut next = (*pending.counterpart).clone();
    let mut counterpart = current.clone();
    counterpart.pending_policy = None;
    next.pending_policy = Some(PendingPolicy {
        stage: PolicyStage::Starting,
        transfer: pending.transfer,
        counterpart: Box::new(counterpart),
        mode: pending.mode.clone(),
        counterpart_model_sha256: pending.model_sha256.clone(),
        model_sha256: pending.counterpart_model_sha256.clone(),
        control_start: None,
        release: pending.release.as_ref().map(|_| ReleaseProgress::default()),
    });
    Ok(next)
}

impl Target {
    fn probe_deadline(&self) -> Result<Instant> {
        Instant::now()
            .checked_add(Duration::from_secs(self.probe_timeout_seconds.get()))
            .context("provider probe timeout is out of range")
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == 3,
            "unsupported policy target version"
        );
        for path in [&self.activation, &self.installations] {
            ensure!(path.is_absolute(), "policy target paths must be absolute");
        }
        Ok(())
    }

    fn services(&self, inputs: &InstallInputs) -> Result<Services> {
        use clap::Parser;

        let fleet = inputs
            .providers
            .get(CONTROL)
            .and_then(ProviderLaunch::config)
            .context("missing managed Fleet configuration")?;
        let fleet: serde_json::Value = serde_json::from_slice(fleet)?;
        ensure!(
            fleet
                .pointer("/control/observation_only")
                .and_then(serde_json::Value::as_bool)
                != Some(true),
            "policy deployment requires a writable Fleet configuration"
        );

        let package = &inputs.manifest.release.board_runtime;
        let installer = package
            .artifact("onboard")
            .context("missing Onboard launcher")?;
        let binding = inputs
            .policy_services
            .as_ref()
            .context("installation has no approved policy services")?;
        let manager = binding.manager;
        let mut control = None;
        let mut skills = Vec::new();
        let mut console = None;
        let mut peripherals = Vec::new();
        for (artifact, unit) in &binding.units {
            let (object,): (String,) = manager.bus(&[
                "call",
                SYSTEMD,
                MANAGER_PATH,
                MANAGER,
                "LoadUnit",
                "s",
                unit,
            ])?;
            ensure!(
                manager.show(unit, "Id")? == *unit
                    && manager.show(unit, "LoadState")? == "loaded"
                    && manager.show(unit, "NeedDaemonReload")? == "no",
                "systemd unit {unit:?} is not loaded with its current approved definition"
            );
            let starts = manager.service_commands(&object, "ExecStart")?;
            let [(program, argv, ignore_failure, ..)] = starts.as_slice() else {
                bail!("systemd unit {unit:?} requires one direct Onboard ExecStart");
            };
            ensure!(
                program.is_absolute()
                    && argv
                        .first()
                        .is_some_and(|value| Path::new(value) == program)
                    && !ignore_failure,
                "systemd unit {unit:?} requires a direct Onboard ExecStart"
            );
            let launch = crate::Cli::try_parse_from(argv)
                .with_context(|| format!("invalid Onboard ExecStart for systemd unit {unit:?}"))?;
            let crate::Command::Exec {
                activation: Some(activation),
                artifact: selected_artifact,
                prepare_attitude: false,
                arguments,
                ..
            } = launch.command
            else {
                bail!("systemd unit {unit:?} does not launch from the policy activation");
            };
            ensure!(
                activation == self.activation && arguments.is_empty(),
                "systemd unit {unit:?} does not launch from the policy activation"
            );
            ensure!(
                selected_artifact == *artifact,
                "systemd unit {unit:?} must launch its approved provider instance {artifact:?}"
            );
            ensure!(
                Hashed::new(regular_file(&program.canonicalize()?)?).finish()?
                    == installer.build.sha256,
                "systemd unit {unit:?} does not use the approved Onboard launcher"
            );
            let role = ServiceRole::read(inputs, artifact)?;
            if role == ServiceRole::Attitude {
                manager.confirm_attitude_preparation(&object, unit, &self.activation, program)?;
            }
            if role == ServiceRole::S2 {
                ensure!(
                    manager.show(unit, "Type")? == "notify"
                        && manager.show(unit, "NotifyAccess")? == "all",
                    "S2 Host unit {unit:?} must accept readiness from its notifier child"
                );
            }
            if !matches!(
                role,
                ServiceRole::Fleet | ServiceRole::Skill | ServiceRole::Console
            ) {
                ensure!(
                    manager.show(unit, "KillMode")? == "control-group",
                    "managed provider unit {unit:?} must stop its entire control group"
                );
            }
            let member = Service {
                unit: unit.clone(),
                artifact: artifact.clone(),
                role,
            };
            match role {
                ServiceRole::Fleet => control = Some(member),
                ServiceRole::Skill => skills.push(member),
                ServiceRole::Console => console = Some(member),
                _ => peripherals.push(member),
            }
        }
        let control = control.context("policy target has no Board Control service")?;
        if let Some(attitude) = peripherals
            .iter()
            .find(|service| service.role == ServiceRole::Attitude)
        {
            let unit = &attitude.unit;
            let mut readers = vec![&control];
            if let Some(gimbal) = peripherals
                .iter()
                .find(|service| service.role == ServiceRole::Gimbal)
                && AttitudeSource::from_gimbal(&inputs.providers[&gimbal.artifact])?.is_some()
            {
                readers.push(gimbal);
            }
            for reader in readers {
                for property in ["Wants", "After"] {
                    ensure!(
                        manager
                            .show(&reader.unit, property)?
                            .split_ascii_whitespace()
                            .any(|name| name == unit),
                        "Control unit {:?} must list the attitude unit {unit:?} in {property}",
                        reader.unit
                    );
                }
            }
        }
        peripherals.sort_by_key(|service| service.role);
        Ok(Services {
            manager,
            control,
            skills,
            console,
            peripherals,
        })
    }

    fn probe(&self, program: &Path, user: Option<&String>) -> Result<Command> {
        if let Some(user) = user {
            let mut command = host_command(RUNUSER, "runuser")?;
            command.args(["--user", user, "--"]).arg(program);
            Ok(command)
        } else {
            Ok(Command::new(program))
        }
    }
}

impl ServiceManager {
    fn scope(&self) -> &'static str {
        match self {
            Self::System => "--system",
            Self::User => "--user",
        }
    }

    fn system(&self) -> Result<Command> {
        let mut command = host_command(SYSTEMCTL, "systemctl")?;
        command.args([self.scope(), "--no-pager", "--no-ask-password"]);
        Ok(command)
    }

    fn bus<T: DeserializeOwned>(&self, arguments: &[&str]) -> Result<T> {
        #[derive(Deserialize)]
        struct Reply<T> {
            data: T,
        }
        let mut command = host_command(BUSCTL, "busctl")?;
        command.args([self.scope(), "--json=short"]).args(arguments);
        let output = run_probe(&mut command, None).context("read systemd unit over D-Bus")?;
        Ok(response::<Reply<T>>(output, "systemd unit lookup")?.data)
    }

    fn service_commands(&self, object: &str, property: &str) -> Result<Vec<UnitCommand>> {
        self.bus(&[
            "get-property",
            SYSTEMD,
            object,
            "org.freedesktop.systemd1.Service",
            property,
        ])
    }

    pub(super) fn confirm_launch_unit(self, expected: &str) -> Result<String> {
        let (unit,): (String,) = self
            .bus(&[
                "call",
                SYSTEMD,
                MANAGER_PATH,
                MANAGER,
                "GetUnitByPID",
                "u",
                &std::process::id().to_string(),
            ])
            .context("resolve the policy launcher's systemd unit")?;
        let name: String = self.bus(&[
            "get-property",
            SYSTEMD,
            &unit,
            "org.freedesktop.systemd1.Unit",
            "Id",
        ])?;
        ensure!(
            name == expected,
            "policy service requires systemd unit {expected:?}, current unit is {name:?}"
        );
        Ok(unit)
    }

    pub(super) fn confirm_attitude_preparation(
        self,
        object: &str,
        unit: &str,
        activation: &Path,
        launcher: &Path,
    ) -> Result<()> {
        let commands = self.service_commands(object, "ExecStartPre")?;
        let [(program, argv, ignore_failure, ..)] = commands.as_slice() else {
            bail!("systemd unit {unit:?} requires one direct BMI088 ExecStartPre");
        };
        ensure!(
            !ignore_failure
                && program.is_absolute()
                && argv
                    .first()
                    .is_some_and(|value| Path::new(value) == program)
                && program.canonicalize()? == launcher.canonicalize()?,
            "systemd unit {unit:?} requires its Onboard launcher for BMI088 preparation"
        );
        let launch = <crate::Cli as clap::Parser>::try_parse_from(argv)
            .with_context(|| format!("invalid BMI088 ExecStartPre for systemd unit {unit:?}"))?;
        ensure!(
            matches!(launch.command, crate::Command::Exec {
                activation: Some(selected), artifact, prepare_attitude: true, arguments, ..
            } if selected == activation && artifact == ATTITUDE && arguments.is_empty()),
            "systemd unit {unit:?} must prepare the approved body attitude activation"
        );
        Ok(())
    }

    fn show(&self, unit: &str, property: &str) -> Result<String> {
        let mut command = self.system()?;
        command.args(["show", "--value", "--property", property, "--", unit]);
        let output =
            run_probe(&mut command, None).with_context(|| format!("read {property} for {unit}"))?;
        ensure!(
            output.status.success(),
            "systemd could not read {property}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn unit(&self, action: &str, unit: &str) -> Result<()> {
        let mut command = self.system()?;
        command.args([action, "--", unit]);
        let output =
            run_probe(&mut command, None).with_context(|| format!("systemd {action} {unit}"))?;
        ensure!(
            output.status.success(),
            "systemd {action} failed for {unit} ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    }

    fn running_pid(&self, unit: &str, installation: &Path) -> Result<u32> {
        ensure!(
            self.show(unit, "ActiveState")? == "active",
            "systemd unit {unit:?} is not active"
        );
        let pid: u32 = self.show(unit, "MainPID")?.parse()?;
        ensure!(
            pid != 0
                && fs::read_link(format!("/proc/{pid}/cwd"))? == installation.canonicalize()?,
            "systemd unit {unit:?} is running from a different installation"
        );
        Ok(pid)
    }
}

impl ServiceRole {
    fn read(inputs: &InstallInputs, id: &str) -> Result<Self> {
        if matches!(inputs.providers.get(id), Some(ProviderLaunch::Media(_))) {
            return Ok(Self::Media);
        }
        let package = &inputs.manifest.release.board_runtime;
        let artifact = package.artifact(id).context("missing managed artifact")?;
        Ok(match id {
            CONTROL => Self::Fleet,
            ATTITUDE => Self::Attitude,
            GIMBAL_CONTROL => Self::Gimbal,
            CONSOLE => Self::Console,
            RECORDER => Self::Recorder,
            _ if matches!(
                artifact.board_application(),
                Some(BoardApplication::RealtimeRelay)
            ) =>
            {
                Self::RealtimeRelay
            }
            _ if artifact.is_skill_provider() => Self::Skill,
            _ if package.is_s2_host(artifact)? => Self::S2,
            _ => bail!("provider instance {id:?} has no managed release lifecycle"),
        })
    }
}

impl Services {
    fn gimbal(&self) -> Option<&Service> {
        self.peripherals
            .iter()
            .find(|service| service.role == ServiceRole::Gimbal)
    }

    fn recorder(&self) -> Option<&Service> {
        self.peripherals
            .iter()
            .find(|service| service.role == ServiceRole::Recorder)
    }

    fn confirm_current(
        &self,
        root: &Path,
        inputs: &InstallInputs,
        stage: Option<PolicyStage>,
    ) -> Result<()> {
        for service in std::iter::once(&self.control)
            .chain(&self.skills)
            .chain(&self.console)
            .chain(&self.peripherals)
        {
            match self.manager.show(&service.unit, "ActiveState")?.as_str() {
                "active" => {
                    ensure!(
                        matches!(
                            stage,
                            None | Some(
                                PolicyStage::Closing
                                    | PolicyStage::Preparing
                                    | PolicyStage::Opening
                            )
                        ) || service.artifact == CONTROL,
                        "Skill service {:?} is active during a pending policy selection",
                        service.unit
                    );
                    service.confirm_running(&self.manager, root, inputs, stage)?;
                }
                "inactive" | "failed" => service.confirm_stopped(&self.manager)?,
                "activating"
                    if (service.artifact == CONTROL
                        && stage.is_some_and(PolicyStage::permits_control_launch))
                        || stage == Some(PolicyStage::Preparing) => {}
                state => bail!(
                    "cannot deploy while systemd unit {:?} is {state}",
                    service.unit
                ),
            }
        }
        Ok(())
    }
}

impl Service {
    fn confirm_running(
        &self,
        manager: &ServiceManager,
        root: &Path,
        inputs: &InstallInputs,
        stage: Option<PolicyStage>,
    ) -> Result<u32> {
        let pid = manager.running_pid(&self.unit, root)?;
        let running = fs::read(format!("/proc/{pid}/cmdline"))?;
        let purposes: &[_] = match (self.role, stage) {
            (ServiceRole::Fleet, Some(PolicyStage::Reconciling)) => {
                &[StartupPurpose::SettlementOnly]
            }
            (
                ServiceRole::Fleet | ServiceRole::Gimbal,
                Some(PolicyStage::Closing | PolicyStage::Reconciling | PolicyStage::Drained),
            ) => &[StartupPurpose::Ordinary, StartupPurpose::SettlementOnly],
            (ServiceRole::Skill, Some(PolicyStage::Preparing | PolicyStage::Opening)) => {
                &[StartupPurpose::PreparedSkill]
            }
            (ServiceRole::Skill, Some(PolicyStage::Closing) | None) => {
                &[StartupPurpose::Ordinary, StartupPurpose::PreparedSkill]
            }
            _ => &[StartupPurpose::Ordinary],
        };
        let peripheral = !matches!(
            self.role,
            ServiceRole::Fleet | ServiceRole::Skill | ServiceRole::Console
        );
        let executable = peripheral
            .then(|| fs::read_link(format!("/proc/{pid}/exe")))
            .transpose()?;
        for &purpose in purposes {
            let expected = provider_command(root, inputs, &self.artifact, &[], purpose)?;
            ensure!(
                executable
                    .as_deref()
                    .is_none_or(|path| path == Path::new(expected.get_program())),
                "systemd unit {:?} is not running the approved provider executable",
                self.unit
            );
            let mut argv = Vec::new();
            for argument in std::iter::once(expected.get_program()).chain(expected.get_args()) {
                argv.extend_from_slice(argument.as_bytes());
                argv.push(0);
            }
            if running == argv
                || !peripheral
                    && running
                        .strip_suffix(argv.as_slice())
                        .is_some_and(|prefix| prefix.ends_with(&[0]))
            {
                return Ok(pid);
            }
        }
        bail!(
            "systemd unit {:?} is not running the approved provider command",
            self.unit
        )
    }

    fn confirm_stopped(&self, manager: &ServiceManager) -> Result<()> {
        let state = manager.show(&self.unit, "ActiveState")?;
        let pid = manager.show(&self.unit, "MainPID")?;
        ensure!(
            matches!(state.as_str(), "inactive" | "failed") && pid == "0",
            "systemd unit {:?} has not stopped (state {state}, MainPID {pid})",
            self.unit
        );
        Ok(())
    }
}

impl Deployment<'_> {
    fn control_start_marker(&self) -> Result<ControlStartMarker> {
        self.start_marker(&self.services.control.unit)
    }

    fn start_marker(&self, unit: &str) -> Result<ControlStartMarker> {
        let manager = &self.services.manager;
        Ok(ControlStartMarker {
            boot_id: fs::read_to_string("/proc/sys/kernel/random/boot_id")?
                .trim()
                .into(),
            main_started_at: manager
                .show(unit, "ExecMainStartTimestampMonotonic")?
                .parse()?,
            inactive_exit_at: Some(
                manager
                    .show(unit, "InactiveExitTimestampMonotonic")?
                    .parse()?,
            ),
        })
    }

    fn ensure_control(&self, selected: &Launch) -> Result<()> {
        let state = self.control_state()?;
        if state == "activating" {
            ensure!(
                self.wait_for_control_start()? == "active",
                "the pending Control startup did not remain active"
            );
            return self.confirm_control_pid(selected);
        }
        self.start_control_in_state(selected, &state)
    }

    fn wait_for_control_start(&self) -> Result<String> {
        self.wait_for_start(&self.services.control.unit)
    }

    fn wait_for_start(&self, unit: &str) -> Result<String> {
        let started = Instant::now();
        let timeout = Duration::from_secs(self.target.probe_timeout_seconds.get());
        loop {
            let state = self.services.manager.show(unit, "ActiveState")?;
            if state != "activating" {
                return Ok(state);
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            ensure!(
                !remaining.is_zero(),
                "the pending startup for {unit:?} is still running"
            );
            std::thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    fn start_control_in_state(&self, selected: &Launch, state: &str) -> Result<()> {
        let control = &self.services.control;
        let manager = &self.services.manager;
        match state {
            "active" => {}
            "inactive" | "failed" => {
                control.confirm_stopped(manager)?;
                manager.unit("start", &control.unit)?;
            }
            state => bail!("cannot resume deployment while Control is {state}"),
        }
        self.confirm_control_pid(selected)
    }

    fn confirm_control_pid(&self, selected: &Launch) -> Result<()> {
        self.services
            .manager
            .running_pid(&self.services.control.unit, &selected.installation)?;
        Ok(())
    }

    fn start_skill(&self, installed: &VerifiedInstallation) -> Result<()> {
        for service in &self.services.skills {
            self.services.manager.unit("start", &service.unit)?;
            service.confirm_running(
                &self.services.manager,
                &installed.root,
                &installed.inputs,
                None,
            )?;
        }
        Ok(())
    }

    fn stop_skill(&self) -> Result<()> {
        for service in self.services.console.iter().chain(&self.services.skills) {
            match self
                .services
                .manager
                .show(&service.unit, "ActiveState")?
                .as_str()
            {
                "active" | "activating" => self.services.manager.unit("stop", &service.unit)?,
                "inactive" | "failed" => {}
                state => bail!("cannot deploy while the Skill unit is {state}"),
            }
            service.confirm_stopped(&self.services.manager)?;
        }
        Ok(())
    }

    fn confirm_body_feedback(&self, installed: &VerifiedInstallation) -> Result<()> {
        let providers = &installed.inputs.providers;
        let fleet = providers
            .get(CONTROL)
            .context("missing Fleet configuration")?;
        let gimbal = providers
            .get(GIMBAL_CONTROL)
            .map(AttitudeSource::from_gimbal)
            .transpose()?
            .flatten();
        let readers: Vec<_> = [
            (CONTROL, AttitudeSource::configured(fleet)?.is_some()),
            (GIMBAL_CONTROL, gimbal.is_some()),
        ]
        .into_iter()
        .filter_map(|(reader, uses_attitude)| uses_attitude.then_some(reader))
        .collect();
        if !readers.is_empty() {
            wait_for_body_feedback(
                self.target.probe_deadline()?,
                &readers,
                |reader, deadline| {
                    self.manage_provider_until(installed, reader, "status", deadline)
                },
            )?;
        }
        Ok(())
    }

    fn manage_provider(
        &self,
        installed: &VerifiedInstallation,
        id: &str,
        action: &str,
    ) -> Result<ManagedStatus> {
        self.manage_provider_until(installed, id, action, self.target.probe_deadline()?)
    }

    fn manage_provider_until(
        &self,
        installed: &VerifiedInstallation,
        id: &str,
        action: &str,
        deadline: Instant,
    ) -> Result<ManagedStatus> {
        let VerifiedInstallation { root, inputs } = installed;
        let control = inputs
            .manifest
            .release
            .board_runtime
            .artifact(id)
            .with_context(|| format!("missing installed {id:?}"))?;
        let mut command = self.target.probe(
            &root.join(PAYLOAD).join(control.path()),
            self.target.supervisor_user.as_ref(),
        )?;
        command
            .current_dir(root)
            .args([action, "--config"])
            .arg(root.join(CONFIG).join(config_name(id)))
            .stdin(Stdio::null());
        let output = probe_output_until(&mut command, deadline)
            .with_context(|| format!("run {id} {action}"))?;
        let result: ManagedStatus = response(output, &format!("{id} {action}"))?;
        if id == CONTROL {
            ensure!(
                self.policy
                    .is_none_or(|(_, binding)| result.binding == binding),
                "managed Control binding differs from the profile"
            );
        }
        Ok(result)
    }

    fn query(
        &self,
        installed: &VerifiedInstallation,
        selection: &PolicySelection,
        expected: &str,
    ) -> Result<()> {
        let VerifiedInstallation { root, inputs } = installed;
        let control = inputs
            .manifest
            .release
            .board_runtime
            .artifact(CONTROL)
            .context("missing installed Board Control")?;
        let mut command = self.target.probe(
            &root.join(PAYLOAD).join(control.path()),
            self.target.operator_user.as_ref(),
        )?;
        command
            .current_dir(root)
            .arg("query-mode")
            .arg("--socket")
            .arg(&selection.control_socket)
            .args(["--binding", &selection.binding, "--mode", &selection.mode])
            .stdin(Stdio::null());
        let output = run_probe(&mut command, Some(self.target.probe_timeout_seconds))?;
        let outcome: PolicyStatus = response(output, "installed Board Control query-mode")?;
        ensure!(
            outcome.binding == selection.binding
                && outcome.mode == selection.mode
                && outcome.model_sha256 == expected,
            "installed Board Control returned a different policy identity"
        );
        Ok(())
    }

    fn ready(&self, launch: &Launch, expected: Option<&str>) -> Result<VerifiedInstallation> {
        let installed = verify_installation(launch)?;
        self.services.control.confirm_running(
            &self.services.manager,
            &installed.root,
            &installed.inputs,
            None,
        )?;
        let status = self.manage_provider(&installed, CONTROL, "status")?;
        ensure!(
            status.state == "Standby",
            "Control reports {}, expected Standby",
            status.state
        );
        if let Some((mode, binding)) = self.policy {
            let selection = describe_policy(
                &installed.root,
                &installed.inputs,
                mode,
                Some(self.target.probe_timeout_seconds),
            )?;
            ensure!(
                selection.binding == binding,
                "Board Control binding changed"
            );
            self.query(
                &installed,
                &selection,
                expected.context("missing pending model SHA-256")?,
            )?;
            self.confirm_body_feedback(&installed)?;
        } else if let Some(release) = self.release {
            release.check_modes(self, &installed, &status.binding)?;
        }
        Ok(installed)
    }

    fn control_state(&self) -> Result<String> {
        self.services
            .manager
            .show(&self.services.control.unit, "ActiveState")
    }

    fn drain_control(&self, installed: &VerifiedInstallation, stage: PolicyStage) -> Result<()> {
        let control = &self.services.control;
        control.confirm_running(
            &self.services.manager,
            &installed.root,
            &installed.inputs,
            Some(stage),
        )?;
        let status = self.manage_provider(installed, CONTROL, "drain")?;
        ensure!(
            status.state == "Drained",
            "original installation remains selected; Control reports {}, expected Drained",
            status.state
        );
        Ok(())
    }

    fn stop_drained_control(&self, installed: &VerifiedInstallation) -> Result<()> {
        let manager = &self.services.manager;
        let control = &self.services.control;
        if self.control_state()? == "active" {
            control.confirm_running(
                manager,
                &installed.root,
                &installed.inputs,
                Some(PolicyStage::Drained),
            )?;
            manager.unit("stop", &control.unit)?;
        }
        control.confirm_stopped(manager)
    }

    fn switch(
        &self,
        old: &Launch,
        installed: &VerifiedInstallation,
        next: &Launch,
        directory: &Path,
        old_model: &str,
        new_model: &str,
    ) -> Result<()> {
        let mut closed = old.clone();
        closed.pending_policy = Some(PendingPolicy {
            stage: PolicyStage::Closing,
            transfer: PolicyTransfer::Replace,
            counterpart: Box::new(next.clone()),
            mode: self.policy.map(|(mode, _)| mode.into()),
            counterpart_model_sha256: Some(new_model.into()),
            model_sha256: Some(old_model.into()),
            control_start: None,
            release: None,
        });
        self.activate(&closed, directory)?;
        self.resume(&closed, installed, directory)
    }

    fn resume(
        &self,
        launch: &Launch,
        installed: &VerifiedInstallation,
        directory: &Path,
    ) -> Result<()> {
        let pending = launch
            .pending_policy
            .as_ref()
            .context("missing pending policy selection")?;
        match pending.stage {
            PolicyStage::Closing => {
                let mut closing = launch.clone();
                if let Some(release) = self.release {
                    release.close_recorder(self, &mut closing, installed, directory, false)?;
                }
                let pending = closing
                    .pending_policy
                    .as_ref()
                    .context("missing closing release")?;
                self.stop_skill()?;
                if matches!(self.control_state()?.as_str(), "inactive" | "failed") {
                    self.services
                        .control
                        .confirm_stopped(&self.services.manager)?;
                    let observed = self.control_start_marker()?;
                    let unstarted = pending
                        .control_start
                        .as_ref()
                        .is_some_and(|before| before.same_main_start(&observed));
                    if !unstarted {
                        let mut recovery = closing.clone();
                        recovery.pending_policy = Some(PendingPolicy {
                            stage: PolicyStage::Reconciling,
                            control_start: None,
                            ..pending.clone()
                        });
                        self.activate(&recovery, directory)?;
                        return self.reconcile(&recovery, installed, directory);
                    }
                } else {
                    self.drain_control(installed, PolicyStage::Closing)?;
                }
                self.record_drain(&closing, installed, directory)
            }
            PolicyStage::Reconciling => self.reconcile(launch, installed, directory),
            PolicyStage::Drained => self.stop_and_switch(launch, installed, directory),
            PolicyStage::Starting => self.finish_selection(launch, directory),
            PolicyStage::Preparing | PolicyStage::Opening => self
                .release
                .context("missing whole-release selection")?
                .finish(self, launch, installed, directory),
        }
    }

    fn reconcile(
        &self,
        launch: &Launch,
        installed: &VerifiedInstallation,
        directory: &Path,
    ) -> Result<()> {
        self.ensure_control(launch)
            .context("cannot re-open the selected Control ledger for drain")?;
        self.drain_control(installed, PolicyStage::Reconciling)?;
        self.record_drain(launch, installed, directory)
    }

    fn record_drain(
        &self,
        launch: &Launch,
        installed: &VerifiedInstallation,
        directory: &Path,
    ) -> Result<()> {
        let mut drained = launch.clone();
        if let Some(release) = self.release {
            release.settle_gimbal(self, &mut drained, installed, directory)?;
            release.close_recorder(self, &mut drained, installed, directory, true)?;
        }
        let pending = drained
            .pending_policy
            .as_ref()
            .context("missing pending policy selection")?;
        drained.pending_policy = Some(PendingPolicy {
            stage: PolicyStage::Drained,
            control_start: None,
            ..pending.clone()
        });
        self.activate(&drained, directory)?;
        self.stop_and_switch(&drained, installed, directory)
    }

    fn stop_and_switch(
        &self,
        drained: &Launch,
        installed: &VerifiedInstallation,
        directory: &Path,
    ) -> Result<()> {
        if let Some(release) = self.release {
            release.stop_peripherals(self, installed)?;
        }
        self.stop_drained_control(installed)?;
        self.start_counterpart(drained, directory)
    }

    fn start_counterpart(&self, selected: &Launch, directory: &Path) -> Result<()> {
        let next = opposite_selection(selected)?;
        self.activate(&next, directory)?;
        self.finish_selection(&next, directory)
    }

    fn finish_selection(&self, selected: &Launch, directory: &Path) -> Result<()> {
        let pending = selected
            .pending_policy
            .as_ref()
            .context("missing pending policy selection")?;
        let mut selection = selected.clone();
        let mut starting = pending.clone();
        let state = self.control_state()?;
        let waiting = state == "activating";
        let state = if waiting {
            self.wait_for_control_start()?
        } else {
            state
        };
        let mut failed_attempt = waiting && state != "active";
        if starting.transfer == PolicyTransfer::Replace
            && !failed_attempt
            && matches!(state.as_str(), "inactive" | "failed")
        {
            self.services
                .control
                .confirm_stopped(&self.services.manager)?;
            let observed = self.control_start_marker()?;
            if let Some(before) = &starting.control_start {
                failed_attempt = observed.attempted_since(before);
            } else {
                starting.control_start = Some(observed);
                selection.pending_policy = Some(starting.clone());
                self.activate(&selection, directory)?;
            }
        }
        let start = (|| {
            ensure!(
                !failed_attempt,
                "the pending Control startup did not remain active"
            );
            self.start_control_in_state(&selection, &state)
        })();
        let readiness = activation_readiness(start, || {
            self.ready(&selection, starting.model_sha256.as_deref())
        });
        let installed = match readiness {
            Ok(installed) => installed,
            Err(ActivationFailure::StartUnconfirmed(error)) => {
                return Err(error)
                    .context("could not confirm systemd startup; retry the pending selection");
            }
            Err(ActivationFailure::Rejected(error))
                if starting.transfer == PolicyTransfer::Replace =>
            {
                return self.restore(&selection, &starting, directory, error);
            }
            Err(ActivationFailure::Rejected(error)) => {
                return Err(error).context("could not confirm restored Control readiness");
            }
        };
        if let Some(release) = self.release {
            starting.stage = PolicyStage::Preparing;
            starting.control_start = None;
            selection.pending_policy = Some(starting);
            self.activate(&selection, directory)?;
            return release.finish(self, &selection, &installed, directory);
        }
        selection.pending_policy = None;
        self.activate(&selection, directory)
            .context("Control is running; could not persist the confirmed selection")?;
        self.start_skill(&installed)
            .context("selection is active; could not start the configured Skill unit")
    }

    fn restore(
        &self,
        selected: &Launch,
        pending: &PendingPolicy,
        directory: &Path,
        error: anyhow::Error,
    ) -> Result<()> {
        let original = &pending.counterpart.installation;
        let mut closing = selected.clone();
        closing.pending_policy = Some(PendingPolicy {
            stage: PolicyStage::Closing,
            transfer: PolicyTransfer::Restore,
            release: pending
                .release
                .as_ref()
                .map(|progress| {
                    Ok::<_, anyhow::Error>(ReleaseProgress::closing(
                        progress.service_may_have_started(self, self.services.gimbal())?,
                        progress.service_may_have_started(self, self.services.recorder())?,
                    ))
                })
                .transpose()?,
            ..pending.clone()
        });
        self.activate(&closing, directory)?;
        let installed = verify_installation(selected)?;
        self.resume(&closing, &installed, directory)
            .with_context(|| {
                format!(
                    "could not restore {} after activation failed: {error:#}",
                    original.display()
                )
            })?;
        bail!(
            "policy activation failed; restored the original installation {}: {error:#}",
            original.display(),
        );
    }

    fn activate(&self, launch: &Launch, directory: &Path) -> Result<()> {
        let prior = regular_file(&self.target.activation)?.metadata()?;
        let mut staged = tempfile::NamedTempFile::new_in(directory)?;
        let owner = staged.as_file().metadata()?;
        if (owner.uid(), owner.gid()) != (prior.uid(), prior.gid()) {
            fchown(
                staged.as_file(),
                Some(Uid::from_raw(prior.uid())),
                Some(Gid::from_raw(prior.gid())),
            )?;
        }
        staged
            .as_file()
            .set_permissions(Permissions::from_mode(prior.mode() & 0o777))?;
        serde_json::to_writer_pretty(&mut staged, launch)?;
        staged.write_all(b"\n")?;
        staged.as_file().sync_all()?;
        staged.persist(&self.target.activation)?;
        sync_directory(directory)
    }
}

enum ActivationFailure {
    StartUnconfirmed(anyhow::Error),
    Rejected(anyhow::Error),
}

fn activation_readiness<T>(
    start: Result<()>,
    ready: impl FnOnce() -> Result<T>,
) -> Result<T, ActivationFailure> {
    match start {
        Err(error) if error.is::<ProbeTimeout>() => Err(ActivationFailure::StartUnconfirmed(error)),
        result => result
            .and_then(|()| ready())
            .map_err(ActivationFailure::Rejected),
    }
}

fn response<T: DeserializeOwned>(output: Output, action: &str) -> Result<T> {
    ensure!(
        output.status.success(),
        "{action} failed ({}): {} {}",
        output.status,
        String::from_utf8_lossy(&output.stdout).trim(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    serde_json::from_slice(&output.stdout).with_context(|| format!("decode {action} response"))
}

fn print_result(launch: &Launch, mode: &str, model: &str, changed: bool) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string(&json!({
            "installation": launch.installation, "manifest_sha256": launch.manifest_sha256,
            "profile_sha256": launch.profile_sha256, "mode": mode, "model_sha256": model, "changed": changed,
        }))?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_retries_unconfirmed_fleet_feedback_with_one_deadline() -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut reports = [None, Some(false), Some(true)].into_iter();
        wait_for_body_feedback(deadline, &[CONTROL], |reader, limit| {
            assert_eq!(reader, CONTROL);
            assert_eq!(limit, deadline);
            let mut report = json!({"binding": "fleet", "state": "Standby"});
            if let Some(value) = reports.next().expect("unexpected additional probe") {
                report["body_feedback_available"] = json!(value);
            }
            Ok(ManagedStatus::deserialize(&report)?)
        })?;
        assert_eq!(reports.next(), None);
        Ok(())
    }

    #[test]
    fn late_fleet_feedback_cannot_open_admission() {
        let deadline = Instant::now() + Duration::from_millis(50);
        assert!(
            wait_for_body_feedback(deadline, &[CONTROL], |_, limit| {
                std::thread::sleep(limit.saturating_duration_since(Instant::now()));
                Ok(ManagedStatus {
                    binding: "fleet".into(),
                    state: "Standby".into(),
                    body_feedback_available: Some(true),
                })
            })
            .is_err()
        );
    }

    #[test]
    fn release_body_feedback_requires_both_readers_in_the_same_probe_round() -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut reports = [
            (CONTROL, true),
            (GIMBAL_CONTROL, false),
            (CONTROL, false),
            (GIMBAL_CONTROL, true),
            (CONTROL, true),
            (GIMBAL_CONTROL, true),
        ]
        .into_iter();
        wait_for_body_feedback(deadline, &[CONTROL, GIMBAL_CONTROL], |reader, limit| {
            assert_eq!(limit, deadline);
            let (expected, available) = reports.next().expect("unexpected additional probe");
            assert_eq!(reader, expected);
            Ok(ManagedStatus {
                binding: reader.into(),
                state: "Standby".into(),
                body_feedback_available: Some(available),
            })
        })?;
        assert_eq!(reports.next(), None);
        Ok(())
    }

    #[test]
    fn an_expired_management_probe_cannot_start_a_process() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut command = Command::new("/bin/sh");
        command
            .current_dir(dir.path())
            .args(["-c", "touch started"]);
        let error = probe_output_until(&mut command, Instant::now()).unwrap_err();
        assert!(error.is::<ProbeTimeout>());
        assert!(!dir.path().join("started").exists());
        Ok(())
    }

    #[test]
    fn a_probe_timeout_only_preserves_selection_during_startup() -> Result<()> {
        let expires = || {
            probe_output(
                Command::new("/bin/sleep").arg("60"),
                Duration::from_millis(50),
            )
            .map(drop)
        };
        assert!(matches!(
            activation_readiness(expires(), || -> Result<()> { panic!("startup is unconfirmed") }),
            Err(ActivationFailure::StartUnconfirmed(error)) if error.is::<ProbeTimeout>()
        ));

        let started = probe_output(&mut Command::new("/bin/true"), Duration::from_secs(5))?;
        assert!(started.status.success());
        assert!(matches!(
            activation_readiness(Ok(()), expires),
            Err(ActivationFailure::Rejected(error)) if error.is::<ProbeTimeout>()
        ));
        Ok(())
    }

    #[test]
    fn resolves_a_system_executable_alias_without_using_path() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let alias = directory.path().join("shell");
        std::os::unix::fs::symlink("/bin/sh", &alias)?;
        let mut command = host_command(alias.to_str().context("test path is not UTF-8")?, "shell")?;
        command
            .env("PATH", directory.path())
            .args(["-c", "printf %s \"$0\""]);
        let output = run_probe(&mut command, None)?;
        assert!(output.status.success());
        assert_eq!(output.stdout, alias.as_os_str().as_bytes());
        Ok(())
    }
}

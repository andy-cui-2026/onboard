// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

pub mod policy;
mod process;
mod qualification;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::{self, Cursor, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tar::{Archive, Builder, Header};

use crate::contract::{
    Artifact, BuildRecords, Manifest, Package, Release, SdkPins, ensure_hex, require_board_host,
};
use crate::profile::{MediaLaunch, PolicyServices, Profile, ProviderLaunch};

const MANIFEST: &str = "release.json";
const PROFILE: &str = "profile.json";
const BOARD_ARCHIVE: &str = "board-runtime.tar";
const PAYLOAD: &str = "payload";
const CONFIG: &str = "config";

pub fn assemble(
    lock: &Path,
    inputs: &Path,
    sdk_inputs: &Path,
    (build_records, approved_sha256): (&Path, &str),
    output: &Path,
) -> Result<()> {
    let lock: Release<String> = parse(lock, &read(lock)?)?;
    ensure_hex(approved_sha256, 64).context("invalid approved build records SHA-256")?;
    let bytes = read(build_records)?;
    let build_records_sha256 = sha256(&bytes);
    ensure!(
        build_records_sha256 == approved_sha256,
        "build records SHA-256 differs from the approved digest"
    );
    let records: BuildRecords = parse(build_records, &bytes)?;
    let release = lock.resolve(records)?;
    for (layer, sdks) in release.sdks.layers() {
        for sdk in sdks {
            let path = sdk_inputs.join(layer).join(&sdk.asset);
            let actual = Hashed::new(regular_file(&path)?).finish()?;
            ensure!(
                actual == sdk.build.sha256,
                "{layer} SDK SHA-256 differs for {}",
                path.display()
            );
        }
    }
    publish(output, |root| {
        let archive_sha256 = build_archive(
            &release.board_runtime,
            &root.join(BOARD_ARCHIVE),
            |artifact| inputs.join(&artifact.id),
        )
        .context("assemble Board Runtime")?;
        let manifest = Manifest {
            release,
            archive_sha256,
            build_records_sha256,
        };
        write(&root.join(MANIFEST), &serde_json::to_vec_pretty(&manifest)?)
    })
}

pub fn install(
    manifest_path: &Path,
    archive_path: &Path,
    profile_path: &Path,
    destination: &Path,
) -> Result<()> {
    let inputs = read_inputs(manifest_path, profile_path, None)?;
    install_prepared(&inputs, archive_path, destination)?;
    report(&inputs)
}

fn install_prepared(inputs: &InstallInputs, archive_path: &Path, destination: &Path) -> Result<()> {
    let package = &inputs.manifest.release.board_runtime;
    publish(destination, |root| {
        let payload = root.join(PAYLOAD);
        let directories = payload_directories(package);
        for path in directories.keys() {
            fs::create_dir(payload.join(path))?;
        }
        extract_archive(
            archive_path,
            package,
            &payload,
            &inputs.manifest.archive_sha256,
        )?;
        for path in directories.keys().rev() {
            sync_directory(&payload.join(path))?;
        }

        let config = root.join(CONFIG);
        fs::create_dir(&config)?;
        for (id, bytes) in inputs.configs() {
            write(&config.join(config_name(id)), bytes)?;
        }
        qualification::validate(root, inputs)?;
        sync_directory(&config)?;
        write(&root.join(MANIFEST), &inputs.manifest_bytes)?;
        write(&root.join(PROFILE), &inputs.profile_bytes)
    })
}

pub fn inspect(root: &Path) -> Result<()> {
    let inputs = read_inputs(&root.join(MANIFEST), &root.join(PROFILE), None)?;
    verify_installed_files(root, &inputs)?;
    report(&inputs)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    schema_version: u32,
    installation: PathBuf,
    manifest_sha256: String,
    profile_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_policy: Option<PendingPolicy>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PendingPolicy {
    stage: PolicyStage,
    transfer: PolicyTransfer,
    counterpart: Box<Launch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    counterpart_model_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    release: Option<policy::ReleaseProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    control_start: Option<ControlStartMarker>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ControlStartMarker {
    boot_id: String,
    main_started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    inactive_exit_at: Option<u64>,
}

impl ControlStartMarker {
    fn same_main_start(&self, other: &Self) -> bool {
        self.boot_id == other.boot_id && self.main_started_at == other.main_started_at
    }

    fn attempted_since(&self, before: &Self) -> bool {
        !self.same_main_start(before) || self.inactive_exit_at != before.inactive_exit_at
    }
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum PolicyStage {
    Closing,
    Drained,
    Starting,
    Preparing,
    Opening,
    Reconciling,
}

impl PolicyStage {
    fn permits_control_launch(self) -> bool {
        matches!(self, Self::Starting | Self::Reconciling)
    }
}

#[derive(Clone, Copy)]
enum StartupPurpose {
    Ordinary,
    PreparedSkill,
    SettlementOnly,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum PolicyTransfer {
    Replace,
    Restore,
}

impl Launch {
    pub fn new(installation: PathBuf, manifest_sha256: String, profile_sha256: String) -> Self {
        Self {
            schema_version: 1,
            installation,
            manifest_sha256,
            profile_sha256,
            pending_policy: None,
        }
    }

    pub fn read(path: &Path) -> Result<Self> {
        let activation: Self = parse(path, &read(path)?)?;
        ensure!(
            activation.schema_version == 1,
            "unsupported activation schema version {}",
            activation.schema_version
        );
        ensure!(
            activation.installation.is_absolute(),
            "activation requires an absolute installation path"
        );
        if let Some(pending) = &activation.pending_policy {
            ensure!(
                pending.counterpart.pending_policy.is_none()
                    && pending.counterpart.schema_version == activation.schema_version
                    && pending.counterpart.installation.is_absolute()
                    && pending.counterpart.installation != activation.installation
                    && (pending.control_start.is_none()
                        || pending.stage == PolicyStage::Starting
                        || (pending.stage == PolicyStage::Closing
                            && pending.transfer == PolicyTransfer::Restore))
                    && (pending.release.is_some()
                        || !matches!(pending.stage, PolicyStage::Preparing | PolicyStage::Opening)),
                "activation has an invalid pending policy selection"
            );
            match (
                &pending.mode,
                &pending.counterpart_model_sha256,
                &pending.model_sha256,
                &pending.release,
            ) {
                (Some(mode), Some(counterpart_model), Some(model), None) if !mode.is_empty() => {
                    for digest in [counterpart_model, model] {
                        ensure_hex(digest, 64).context("invalid pending policy model SHA-256")?;
                    }
                }
                (None, None, None, Some(progress)) => progress.validate(pending.stage)?,
                _ => anyhow::bail!("activation has inconsistent deployment scope"),
            }
        }
        Ok(activation)
    }
}

pub fn exec(
    launch: &Launch,
    activation: Option<&Path>,
    artifact_id: &str,
    prepare_attitude: bool,
    arguments: &[OsString],
) -> Result<()> {
    let from_activation = activation.is_some();
    ensure!(
        !prepare_attitude || artifact_id == crate::contract::ATTITUDE && arguments.is_empty(),
        "BMI088 preparation requires the approved body attitude provider without launch overrides"
    );
    let VerifiedInstallation { root, inputs } = verify_installation(launch)?;
    let artifact = inputs.manifest.release.board_runtime.artifact(artifact_id);
    let bound = inputs
        .policy_services
        .as_ref()
        .and_then(|services| services.units.get(artifact_id));
    let skill = artifact.is_some_and(Artifact::is_skill_provider);
    if let Some(pending) = &launch.pending_policy {
        let prepared = pending.release.is_some() && pending.stage == PolicyStage::Preparing;
        ensure!(
            !skill || prepared,
            "Skill Runtime requires a confirmed policy activation or release preparation"
        );
        ensure!(
            artifact_id != crate::contract::FLEET_CONTROL || pending.stage.permits_control_launch(),
            "the old policy activation is closed to Control launches"
        );
        let managed_stage = if artifact.is_some_and(|item| item.id == crate::contract::ATTITUDE) {
            pending.release.is_some() && pending.stage.permits_control_launch()
        } else if artifact_id == crate::contract::GIMBAL_CONTROL {
            pending.release.as_ref().is_some_and(|progress| {
                progress.settles_gimbal() || prepared && progress.prepares(artifact_id)
            })
        } else if artifact_id == crate::contract::RECORDER {
            prepared
                && pending
                    .release
                    .as_ref()
                    .is_some_and(|progress| progress.prepares(artifact_id))
        } else {
            prepared
        };
        ensure!(
            bound.is_none() || artifact_id == crate::contract::FLEET_CONTROL || managed_stage,
            "managed provider {artifact_id:?} requires a confirmed activation or its approved release stage"
        );
    }
    if bound.is_some()
        || artifact.is_some_and(Artifact::is_policy_service)
            && (from_activation || inputs.policy_services.is_some())
    {
        ensure!(
            from_activation,
            "policy services must launch from an activation"
        );
        let services = inputs
            .policy_services
            .as_ref()
            .context("policy service is missing its approved systemd binding")?;
        let unit = services
            .units
            .get(artifact_id)
            .context("policy service has no approved systemd unit")?;
        let object = services.manager.confirm_launch_unit(unit)?;
        if artifact_id == crate::contract::ATTITUDE {
            services.manager.confirm_attitude_preparation(
                &object,
                unit,
                activation.context("missing body attitude activation path")?,
                &std::env::current_exe()?,
            )?;
        }
    }
    // The service manager owns the startup deadline for an activation launch.
    if launch
        .pending_policy
        .as_ref()
        .is_some_and(|pending| pending.stage.permits_control_launch())
    {
        policy::verify_pending(launch, &root, &inputs, None)?;
    }
    if prepare_attitude {
        return policy::prepare_attitude(
            inputs
                .providers
                .get(artifact_id)
                .context("no approved body attitude provider")?,
        );
    }
    if let Some(uid) = inputs
        .providers
        .get(artifact_id)
        .and_then(ProviderLaunch::service_uid)
    {
        ensure!(
            rustix::process::geteuid().as_raw() == uid,
            "service {artifact_id:?} requires approved effective UID {uid}"
        );
    }
    let purpose = match &launch.pending_policy {
        Some(_) if skill => StartupPurpose::PreparedSkill,
        Some(pending)
            if artifact_id == crate::contract::FLEET_CONTROL
                && pending.stage == PolicyStage::Reconciling =>
        {
            StartupPurpose::SettlementOnly
        }
        Some(pending)
            if artifact_id == crate::contract::GIMBAL_CONTROL
                && pending
                    .release
                    .as_ref()
                    .is_some_and(policy::ReleaseProgress::settles_gimbal) =>
        {
            StartupPurpose::SettlementOnly
        }
        _ => StartupPurpose::Ordinary,
    };
    let error = provider_command(&root, &inputs, artifact_id, arguments, purpose)?.exec();
    Err(error).with_context(|| format!("execute {artifact_id:?} from {}", root.display()))
}

fn provider_command(
    root: &Path,
    inputs: &InstallInputs,
    artifact_id: &str,
    arguments: &[OsString],
    purpose: StartupPurpose,
) -> Result<Command> {
    if let Some(ProviderLaunch::Media(media)) = inputs.providers.get(artifact_id) {
        ensure!(
            arguments.is_empty(),
            "launch arguments for {artifact_id:?} are fixed by the installed profile"
        );
        let mut command = media_command(root, media);
        command.args(&media.arguments);
        return Ok(command);
    }
    let artifact = inputs
        .manifest
        .release
        .board_runtime
        .artifact(artifact_id)
        .with_context(|| format!("installed package has no artifact {artifact_id:?}"))?;
    ensure!(
        artifact.executable,
        "artifact {artifact_id:?} is not executable"
    );
    ensure!(
        artifact.media_provider()?.is_none(),
        "launch media executable {artifact_id:?} by its approved instance ID"
    );

    let payload = root.join(PAYLOAD);
    let program = payload.join(artifact.path());
    let mut command = Command::new(&program);
    command.current_dir(root);
    let provider = inputs.providers.get(&artifact.id);
    ensure!(
        artifact.config_version.is_none() || provider.is_some(),
        "provider {:?} requires configuration in the installed profile",
        artifact.id
    );
    if let Some(provider) = provider {
        ensure!(
            arguments.is_empty(),
            "launch arguments for {:?} are fixed by the installed profile",
            artifact.id
        );
        match provider {
            ProviderLaunch::Arguments { arguments, .. } => {
                if artifact_id == crate::contract::ATTITUDE {
                    command.arg("serve");
                }
                command.args(arguments.iter().map(|argument| argument.value(&payload)));
            }
            ProviderLaunch::File { entry, .. } => {
                command.args(entry.iter().map(|path| payload.join(path)));
                command.args(["serve", "--config"]);
                command.arg(root.join(CONFIG).join(config_name(&artifact.id)));
                match purpose {
                    StartupPurpose::Ordinary => {}
                    StartupPurpose::PreparedSkill => {
                        command.arg("--prepare");
                    }
                    StartupPurpose::SettlementOnly => {
                        command.arg("--settlement-only");
                    }
                }
            }
            ProviderLaunch::Media(_) => {
                unreachable!("media instance handled before artifact lookup")
            }
        }
    } else {
        command.args(arguments);
    }
    Ok(command)
}

fn media_command(root: &Path, media: &MediaLaunch) -> Command {
    let mut command = Command::new(root.join(PAYLOAD).join(&media.path));
    command.current_dir(root);
    command
}

struct VerifiedInstallation {
    root: PathBuf,
    inputs: InstallInputs,
}

fn verify_installation(launch: &Launch) -> Result<VerifiedInstallation> {
    ensure_hex(&launch.manifest_sha256, 64).context("invalid pinned manifest SHA-256")?;
    ensure_hex(&launch.profile_sha256, 64).context("invalid pinned profile SHA-256")?;
    let root = launch
        .installation
        .canonicalize()
        .with_context(|| format!("resolve {}", launch.installation.display()))?;
    let inputs = read_inputs(
        &root.join(MANIFEST),
        &root.join(PROFILE),
        Some((&launch.manifest_sha256, &launch.profile_sha256)),
    )?;
    verify_installed_files(&root, &inputs)?;
    Ok(VerifiedInstallation { root, inputs })
}

fn verify_installed_files(root: &Path, inputs: &InstallInputs) -> Result<()> {
    let payload = root.join(PAYLOAD);
    let package = &inputs.manifest.release.board_runtime;
    for (path, entries) in payload_directories(package) {
        verify_members(&payload.join(path), entries.into_iter().map(OsString::from))?;
    }
    for artifact in &package.artifacts {
        let path = payload.join(artifact.path());
        let file = regular_file(&path)?;
        ensure!(
            file.metadata()?.permissions().mode() & 0o7777 == artifact.mode(),
            "installed permissions differ for {:?}",
            artifact.id
        );
        let hash = Hashed::new(checked_payload(file, artifact)?).finish()?;
        ensure!(
            hash == artifact.build.sha256,
            "installed SHA-256 differs for {:?}",
            artifact.id
        );
    }

    let config = root.join(CONFIG);
    verify_members(
        &config,
        inputs.configs().map(|(id, _)| config_name(id).into()),
    )?;
    for (id, expected) in inputs.configs() {
        ensure!(
            read(&config.join(config_name(id)))? == expected,
            "installed configuration differs for {id:?}"
        );
    }
    Ok(())
}

struct InstallInputs {
    manifest: Manifest,
    manifest_bytes: Vec<u8>,
    profile_bytes: Vec<u8>,
    providers: BTreeMap<String, ProviderLaunch>,
    policy_services: Option<PolicyServices>,
    motion_scene_sha256: Option<String>,
}

impl InstallInputs {
    fn configs(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.providers
            .iter()
            .filter_map(|(id, input)| input.config().map(|bytes| (id.as_str(), bytes)))
    }
}

fn read_inputs(
    manifest: &Path,
    profile: &Path,
    launch_pins: Option<(&str, &str)>,
) -> Result<InstallInputs> {
    let manifest_bytes = read(manifest)?;
    let profile_bytes = read(profile)?;
    if let Some((manifest_sha256, profile_sha256)) = launch_pins {
        ensure!(
            sha256(&manifest_bytes) == manifest_sha256,
            "installed manifest SHA-256 differs from the launch pin"
        );
        ensure!(
            sha256(&profile_bytes) == profile_sha256,
            "installed profile SHA-256 differs from the launch pin"
        );
    }
    let spec: Manifest = parse(manifest, &manifest_bytes)?;
    spec.validate()?;
    require_board_host()?;
    let profile: Profile = parse(profile, &profile_bytes)?;
    let motion_scene_sha256 = profile.motion_scene_sha256(&spec.release.board_runtime)?;
    let (providers, policy_services) =
        profile.provider_inputs(&spec.release, Path::new(PAYLOAD))?;
    Ok(InstallInputs {
        manifest: spec,
        manifest_bytes,
        profile_bytes,
        providers,
        policy_services,
        motion_scene_sha256,
    })
}

fn config_name(id: &str) -> String {
    format!("{id}.json")
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn report(inputs: &InstallInputs) -> Result<()> {
    #[derive(Serialize)]
    struct Identity<'a> {
        release_version: &'a str,
        robot: &'a str,
        manifest_sha256: String,
        build_records_sha256: &'a str,
        archive_sha256: &'a str,
        profile_sha256: String,
        sdks: &'a SdkPins,
        artifacts: &'a [Artifact],
        config_sha256: BTreeMap<&'a str, String>,
    }

    let identity = Identity {
        release_version: &inputs.manifest.release.release_version,
        robot: &inputs.manifest.release.robot,
        manifest_sha256: sha256(&inputs.manifest_bytes),
        build_records_sha256: &inputs.manifest.build_records_sha256,
        archive_sha256: &inputs.manifest.archive_sha256,
        profile_sha256: sha256(&inputs.profile_bytes),
        sdks: &inputs.manifest.release.sdks,
        artifacts: &inputs.manifest.release.board_runtime.artifacts,
        config_sha256: inputs
            .configs()
            .map(|(id, bytes)| (id, sha256(bytes)))
            .collect(),
    };
    let mut output = io::stdout().lock();
    serde_json::to_writer_pretty(&mut output, &identity)?;
    writeln!(output)?;
    Ok(())
}

fn build_archive(
    package: &Package,
    path: &Path,
    source_path: impl Fn(&Artifact) -> PathBuf,
) -> Result<String> {
    let mut tar = Builder::new(Hashed::new(File::create_new(path)?));
    for artifact in &package.artifacts {
        let path = source_path(artifact);
        let file = regular_file(&path)?;
        let size = file.metadata()?.len();
        let mut source = file.take(size);
        let mut header = Header::new_ustar();
        header.set_size(size);
        header.set_mode(artifact.mode());
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        let mut content = Hashed::new(checked_payload(&mut source, artifact)?);
        tar.append_data(&mut header, artifact.path(), &mut content)
            .with_context(|| format!("archive {}", path.display()))?;
        ensure!(
            content.sha256() == artifact.build.sha256,
            "artifact SHA-256 differs for {:?}",
            artifact.id
        );
        ensure!(
            source.limit() == 0 && source.into_inner().read(&mut [0])? == 0,
            "artifact size changed while archiving {}",
            path.display()
        );
    }
    let archive = tar.into_inner()?;
    archive.inner.sync_all()?;
    Ok(archive.sha256())
}

fn extract_archive(path: &Path, package: &Package, root: &Path, expected: &str) -> Result<()> {
    let mut archive = Archive::new(Hashed::new(regular_file(path)?));
    let check = extract_members(&mut archive, package, root);
    ensure!(
        archive.into_inner().finish()? == expected,
        "archive SHA-256 differs for {}",
        path.display()
    );
    check.with_context(|| format!("verify archive {}", path.display()))
}

fn extract_members<R: Read>(
    archive: &mut Archive<R>,
    package: &Package,
    root: &Path,
) -> Result<()> {
    let mut pending: BTreeMap<_, _> = package
        .artifacts
        .iter()
        .map(|artifact| (artifact.path().as_os_str().as_encoded_bytes(), artifact))
        .collect();
    let max_name_size = pending.keys().map(|name| name.len()).max().unwrap_or(0) as u64 + 1;
    let mut entries = archive.entries()?.raw(true);
    while let Some(entry) = entries.next() {
        let mut entry = entry?;
        let mut long_name = Vec::new();
        if entry.header().as_gnu().is_some() && entry.header().entry_type().is_gnu_longname() {
            ensure!(
                (2..=max_name_size).contains(&entry.size()),
                "invalid archive long name size"
            );
            entry.read_to_end(&mut long_name)?;
            entry = entries
                .next()
                .context("archive long name lacks a member")??;
        }
        let header_name;
        let name = if long_name.is_empty() {
            header_name = entry.path_bytes();
            header_name.as_ref()
        } else {
            CStr::from_bytes_with_nul(&long_name)
                .context("invalid archive long name")?
                .to_bytes()
        };
        let artifact = pending.remove(name).with_context(|| {
            format!(
                "unexpected or duplicate archive member {:?}",
                String::from_utf8_lossy(name)
            )
        })?;
        ensure!(
            entry.header().entry_type().is_file() && entry.header().mode()? == artifact.mode(),
            "archive member {:?} has invalid type or permissions",
            artifact.id
        );
        let mut content = Hashed::new(checked_payload(entry, artifact)?);
        let path = root.join(artifact.path());
        let mut file = File::create_new(&path)?;
        io::copy(&mut content, &mut file).with_context(|| format!("extract {}", path.display()))?;
        ensure!(
            content.sha256() == artifact.build.sha256,
            "artifact SHA-256 differs for {:?}",
            artifact.id
        );
        file.set_permissions(Permissions::from_mode(artifact.mode()))?;
        file.sync_all()?;
    }
    ensure!(
        pending.is_empty(),
        "archive lacks artifacts {:?}",
        pending
            .values()
            .map(|artifact| &artifact.id)
            .collect::<Vec<_>>()
    );
    Ok(())
}

fn checked_payload<R: Read>(content: R, artifact: &Artifact) -> Result<impl Read> {
    let mut reader = content.take(Artifact::HEADER_LEN as u64);
    let mut header = Vec::with_capacity(Artifact::HEADER_LEN);
    reader.read_to_end(&mut header)?;
    artifact
        .validate_payload_header(&header)
        .with_context(|| format!("verify payload {:?}", artifact.id))?;
    Ok(Cursor::new(header).chain(reader.into_inner()))
}

struct Hashed<T> {
    inner: T,
    hash: Sha256,
}

impl<T> Hashed<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
        }
    }

    fn sha256(self) -> String {
        format!("{:x}", self.hash.finalize())
    }

    fn finish(mut self) -> io::Result<String>
    where
        T: Read,
    {
        io::copy(&mut self, &mut io::sink())?;
        Ok(self.sha256())
    }
}

impl<T: Read> Read for Hashed<T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.hash.update(&buffer[..read]);
        Ok(read)
    }
}

impl<T: Write> Write for Hashed<T> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buffer)?;
        self.hash.update(&buffer[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn parse<T: DeserializeOwned>(path: &Path, bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).with_context(|| format!("parse {}", path.display()))
}

fn read(path: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    regular_file(path)?
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    Ok(bytes)
}

fn regular_file(path: &Path) -> Result<File> {
    let file = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )
    .with_context(|| format!("open {}", path.display()))?;
    let file = File::from(file);
    ensure!(
        file.metadata()?.is_file(),
        "{} is not a regular file",
        path.display()
    );
    Ok(file)
}

fn payload_directories(package: &Package) -> BTreeMap<&Path, BTreeSet<&OsStr>> {
    let mut directories = BTreeMap::<_, BTreeSet<_>>::new();
    for artifact in &package.artifacts {
        for entry in artifact.path().ancestors() {
            if let Some(parent) = entry.parent() {
                directories
                    .entry(parent)
                    .or_default()
                    .insert(entry.file_name().expect("validated payload path"));
            }
        }
    }
    directories
}

fn verify_members(path: &Path, expected: impl Iterator<Item = OsString>) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "{} is not an installed directory",
        path.display()
    );
    let expected: BTreeSet<_> = expected.collect();
    let actual = fs::read_dir(path)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<BTreeSet<_>>>()?;
    ensure!(
        actual == expected,
        "unexpected or missing files in {}",
        path.display()
    );
    Ok(())
}

fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = File::create_new(path).with_context(|| format!("create {}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?
        .sync_all()
        .with_context(|| format!("sync directory {}", path.display()))
}

fn publish(destination: &Path, populate: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let name = destination
        .file_name()
        .context("destination needs a directory name")?;
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let destination = parent.join(name);
    let stage = tempfile::Builder::new()
        .prefix(".onboard-")
        .tempdir_in(parent)?;
    let image = stage.path().join("image");
    fs::create_dir(&image)?;
    populate(&image)?;
    sync_directory(&image)?;
    renameat_with(CWD, &image, CWD, &destination, RenameFlags::NOREPLACE)
        .with_context(|| format!("publish new directory {}", destination.display()))?;
    sync_directory(parent)
}

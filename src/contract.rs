// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

const RELEASE_SCHEMA: u32 = 7;
const BUILD_RECORDS_SCHEMA: u32 = 2;
const HARDWARE_SDK: &str = "onboard-hardware-sdk";
pub(crate) const ATTITUDE: &str = "onboard-attitude-provider";
pub(crate) const ATTITUDE_PROFILE: &str = "hwi-attitude-config-v3";
const ATTITUDE_WIRE: &str = "onboard-body-attitude-v2";
const ONBOARD_REPOSITORY: &str = "mimicverse/onboard";
const INSTALLER: &str = "onboard";
const INSTALLER_CONTRACT: &str = "onboard-release-v8";
pub(crate) const FLEET_CONTROL: &str = "robot-control";
pub(crate) const CONSOLE: &str = "onboard-console";
pub(crate) const RECORDER: &str = "onboard-recorder";
const REALTIME_RELAY: &str = "onboard-realtime-relay";
const REALTIME_RELAY_PROFILE: &str = "realtime-relay-config-v1";
pub(crate) const REALTIME_RELAY_WIRE: &str = include_str!("../apps/realtime-wire/protocol-version");
pub(crate) const GIMBAL_CONTROL: &str = "gimbal-control";
const ROBOT_CONTROL_REPOSITORY: &str = "mimicverse/onboard-robot-control";
const BOARD_CONTROL_PROFILE: &str = "control-v2";
const BOARD_CONTROL_CONTRACT: &str = "1";
const SKILL_RUNTIME: &str = "skill-runtime";
const SKILL_RUNTIME_PROFILE: &str = "skill-runtime-profile-v5";
const SKILL_EXECUTION_REPOSITORY: &str = "mimicverse/onboard-skill-execution";
const S2_HOST_PROFILE: &str = "s2-host-v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Platform {
    LinuxAarch64,
}

pub fn require_board_host() -> Result<()> {
    ensure!(
        (std::env::consts::OS, std::env::consts::ARCH) == ("linux", "aarch64"),
        "Board Runtime targets linux-aarch64, but the installer is running on {}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Release<B = Build> {
    pub schema_version: u32,
    pub release_version: String,
    pub robot: String,
    pub sdks: SdkPins<B>,
    pub board_runtime: Package<B>,
}

impl Release<String> {
    pub fn resolve(self, records: BuildRecords) -> Result<Release> {
        let records = records.into_index()?;
        let mut selected = BTreeSet::new();
        let mut build = |digest: &str| -> Result<Build> {
            ensure_hex(digest, 64).context("invalid build record selector")?;
            let record = records.get(digest).with_context(|| {
                format!("no approved build record for artifact SHA-256 {digest}")
            })?;
            selected.insert(record.sha256.as_str());
            Ok(record.clone())
        };
        let mut sdk = |pins: Vec<SdkPin<String>>| -> Result<Vec<SdkPin>> {
            pins.into_iter()
                .map(|pin| {
                    Ok(SdkPin {
                        build: build(&pin.build)
                            .with_context(|| format!("resolve SDK artifact {:?}", pin.asset))?,
                        asset: pin.asset,
                    })
                })
                .collect()
        };
        let sdks = SdkPins {
            hardware_interface: sdk(self.sdks.hardware_interface)?,
            robot_control: sdk(self.sdks.robot_control)?,
            skill_execution: sdk(self.sdks.skill_execution)?,
        };
        let artifacts = self
            .board_runtime
            .artifacts
            .into_iter()
            .map(|artifact| {
                let build = build(&artifact.build)
                    .with_context(|| format!("resolve artifact {:?}", artifact.id))?;
                Ok(Artifact {
                    build,
                    id: artifact.id,
                    path: artifact.path,
                    executable: artifact.executable,
                    config_version: artifact.config_version,
                    config_entry: artifact.config_entry,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let release = Release {
            schema_version: self.schema_version,
            release_version: self.release_version,
            robot: self.robot,
            sdks,
            board_runtime: Package { artifacts },
        };
        release.validate()?;
        if let Some(digest) = records
            .keys()
            .find(|digest| !selected.contains(digest.as_str()))
        {
            bail!("unselected approved build record for artifact SHA-256 {digest}");
        }
        Ok(release)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildRecords {
    schema_version: u32,
    records: Vec<Build>,
}

impl BuildRecords {
    pub(crate) fn from_release(release: &Release) -> Result<Self> {
        let artifacts = release
            .board_runtime
            .artifacts
            .iter()
            .map(|item| &item.build);
        let sdks = release
            .sdks
            .layers()
            .into_iter()
            .flat_map(|(_, pins)| pins.iter().map(|pin| &pin.build));
        let mut index = BTreeMap::new();
        for build in artifacts.chain(sdks) {
            if let Some(prior) = index.insert(&build.sha256, build) {
                ensure!(
                    prior == build,
                    "conflicting build records for artifact SHA-256 {}",
                    build.sha256
                );
            }
        }
        Ok(Self {
            schema_version: BUILD_RECORDS_SCHEMA,
            records: index.into_values().cloned().collect(),
        })
    }

    fn into_index(self) -> Result<BTreeMap<String, Build>> {
        ensure!(
            self.schema_version == BUILD_RECORDS_SCHEMA,
            "unsupported build records schema version {}",
            self.schema_version
        );
        let mut index = BTreeMap::new();
        for build in self.records {
            let key = build.sha256.clone();
            ensure!(
                index.insert(key.clone(), build).is_none(),
                "duplicate build record for artifact SHA-256 {key}"
            );
        }
        Ok(index)
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    #[serde(skip_serializing_if = "Option::is_none")]
    repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_tree: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cargo_package: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hardware_release_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    version: String,
    contract_version: String,
    pub sha256: String,
    platform: Option<Platform>,
    evidence_sha256: String,
    sdk_inputs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    policy_asset: Option<PolicyAsset>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PolicyAsset {
    Model,
    Manifest,
}

impl Build {
    pub(crate) fn platform(&self) -> Option<Platform> {
        self.platform
    }

    pub(crate) fn source_commit(&self) -> Option<&str> {
        self.source_commit.as_deref()
    }

    pub(crate) fn imported_policy(
        asset: PolicyAsset,
        sha256: String,
        evidence_sha256: String,
    ) -> Self {
        Self {
            repository: None,
            source_commit: None,
            source_tree: None,
            cargo_package: None,
            hardware_release_sha256: None,
            role: None,
            version: "1".into(),
            contract_version: "walk-policy-v1".into(),
            sha256,
            platform: None,
            evidence_sha256,
            sdk_inputs: Vec::new(),
            policy_asset: Some(asset),
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(!self.version.trim().is_empty(), "build version is empty");
        ensure!(
            !self.contract_version.trim().is_empty(),
            "contract version is empty"
        );
        match (
            &self.repository,
            &self.source_commit,
            self.cargo_package.as_deref(),
            &self.hardware_release_sha256,
            self.policy_asset,
        ) {
            (Some(repository), Some(source), None, None, None) => {
                ensure!(!repository.trim().is_empty(), "repository is empty");
                ensure_hex(source, 40).context("invalid build source commit")?;
            }
            (None, None, Some(HARDWARE_SDK), None, None) => {
                ensure!(
                    self.platform.is_none() && self.sdk_inputs.is_empty() && self.role.is_none(),
                    "the Hardware Interface SDK must be a standalone Cargo archive"
                );
            }
            (None, None, None, Some(release), None) => {
                ensure_hex(release, 64).context("invalid Hardware Interface release SHA-256")?;
                ensure!(
                    self.platform == Some(Platform::LinuxAarch64) && self.role.is_none(),
                    "a Hardware Interface release executable requires Linux AArch64"
                );
            }
            (None, None, None, None, Some(_)) => {
                ensure!(
                    self.platform.is_none() && self.sdk_inputs.is_empty(),
                    "imported policy data cannot declare a platform or SDK inputs"
                );
            }
            _ => bail!("expected exactly one approved build source"),
        }
        if let Some(tree) = &self.source_tree {
            ensure!(
                self.repository.is_some(),
                "build source tree requires a Git source"
            );
            ensure_hex(tree, 40).context("invalid build source tree")?;
        }
        ensure_hex(&self.sha256, 64).context("invalid build artifact SHA-256")?;
        ensure_hex(&self.evidence_sha256, 64).context("invalid build evidence SHA-256")?;
        let mut inputs = BTreeSet::new();
        for digest in &self.sdk_inputs {
            ensure_hex(digest, 64).context("invalid SDK input SHA-256")?;
            ensure!(
                inputs.insert(digest),
                "duplicate SDK input SHA-256 {digest}"
            );
        }
        Ok(())
    }
}

impl Release {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == RELEASE_SCHEMA,
            "unsupported release schema version {}",
            self.schema_version
        );
        ensure!(
            !self.release_version.trim().is_empty(),
            "release version is empty"
        );
        ensure!(!self.robot.trim().is_empty(), "robot identity is empty");
        self.sdks.validate()?;
        self.board_runtime
            .validate(&self.sdks)
            .context("invalid Board Runtime")
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SdkPins<B = Build> {
    hardware_interface: Vec<SdkPin<B>>,
    robot_control: Vec<SdkPin<B>>,
    skill_execution: Vec<SdkPin<B>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SdkPin<B = Build> {
    pub asset: String,
    pub build: B,
}

impl SdkPins {
    pub fn layers(&self) -> [(&'static str, &[SdkPin]); 3] {
        [
            ("hardware-interface", &self.hardware_interface),
            ("robot-control", &self.robot_control),
            ("skill-execution", &self.skill_execution),
        ]
    }

    fn validate(&self) -> Result<()> {
        self.hardware_sdk()?;
        let mut subjects = BTreeSet::new();
        let mut pending = Vec::new();
        for (layer, pins) in self.layers() {
            ensure!(!pins.is_empty(), "release lacks a {layer} SDK component");
            let mut assets = BTreeSet::new();
            for pin in pins {
                pin.validate(layer)
                    .with_context(|| format!("invalid {layer} SDK pin for {:?}", pin.asset))?;
                ensure!(
                    assets.insert(&pin.asset),
                    "duplicate {layer} SDK asset {:?}",
                    pin.asset
                );
                ensure!(
                    subjects.insert(&pin.build.sha256),
                    "duplicate SDK artifact SHA-256 {}",
                    pin.build.sha256
                );
                pending.push(&pin.build);
            }
        }
        for build in &pending {
            self.validate_sdk_inputs(build)
                .with_context(|| format!("invalid SDK build input for {}", build.sha256))?;
        }

        let mut resolved = BTreeSet::new();
        while !pending.is_empty() {
            let count = pending.len();
            pending.retain(|build| {
                if build
                    .sdk_inputs
                    .iter()
                    .all(|digest| resolved.contains(digest))
                {
                    resolved.insert(&build.sha256);
                    false
                } else {
                    true
                }
            });
            ensure!(pending.len() < count, "cyclic SDK build inputs");
        }
        Ok(())
    }

    fn validate_sdk_inputs(&self, build: &Build) -> Result<()> {
        if build.sdk_inputs.is_empty() {
            return Ok(());
        }
        let layers = self.layers();
        let owner = layers
            .iter()
            .position(|(_, pins)| {
                build.repository.is_some() && pins[0].build.repository == build.repository
            })
            .with_context(|| {
                format!(
                    "{} does not own an SDK layer in this release",
                    build.repository.as_deref().unwrap_or_default()
                )
            })?;
        let allowed = &layers[owner.saturating_sub(1)..=owner];
        for digest in &build.sdk_inputs {
            ensure!(
                allowed
                    .iter()
                    .any(|(_, pins)| pins.iter().any(|pin| &pin.build.sha256 == digest)),
                "SDK input SHA-256 {digest} has no matching pin in an allowed layer for {}",
                build.repository.as_deref().unwrap_or_default()
            );
        }
        Ok(())
    }

    fn validate_board_control_inputs(&self, artifact: &Artifact) -> Result<()> {
        let hardware = self.hardware_sdk()?;
        let control = self.robot_control_sdk()?;
        let mut expected = vec![&hardware.sha256, &control.sha256];
        if artifact.id == FLEET_CONTROL {
            expected.extend(self.skill_sdk_pair()?);
        }
        ensure!(
            artifact.build.sdk_inputs.len() == expected.len()
                && expected
                    .into_iter()
                    .all(|pin| artifact.build.sdk_inputs.contains(pin)),
            "Board Control SDK inputs differ from the pinned SDKs for {:?}",
            artifact.id
        );
        Ok(())
    }

    fn validate_control_client_inputs(&self, build: &Build, repository: &str) -> Result<()> {
        ensure!(
            build.repository.as_deref() == Some(repository),
            "Control client build must come from {repository}"
        );
        let control = self.robot_control_sdk()?;
        ensure!(
            build.sdk_inputs.as_slice() == [control.sha256.as_str()],
            "Control client requires exactly the pinned Robot Control SDK input"
        );
        Ok(())
    }

    fn app_sdk(&self, name: &str) -> Result<&Build> {
        let mut pins = self
            .skill_execution
            .iter()
            .filter(|pin| pin.asset == format!("{name}-{}.crate", pin.build.version));
        let pin = pins
            .next()
            .with_context(|| format!("board application requires the pinned {name} archive"))?;
        ensure!(
            pins.next().is_none(),
            "board application requires a unique {name} archive"
        );
        Ok(&pin.build)
    }

    fn hardware_sdk(&self) -> Result<&Build> {
        let [hardware] = self.hardware_interface.as_slice() else {
            bail!("Board Runtime requires one Hardware Interface SDK pin");
        };
        Ok(&hardware.build)
    }

    pub(crate) fn robot_control_sdk(&self) -> Result<&Build> {
        let [control] = self.robot_control.as_slice() else {
            bail!("Board Runtime requires one Robot Control SDK pin");
        };
        Ok(&control.build)
    }

    fn skill_sdk_pair(&self) -> Result<[&String; 2]> {
        let task = self.app_sdk("onboard-task-api")?;
        let skill = self.app_sdk("onboard-skill-execution-sdk")?;
        ensure!(
            task.source_commit == skill.source_commit
                && skill.sdk_inputs.as_slice() == [task.sha256.as_str()],
            "Task API and Skill Execution SDK must be a matching archive pair"
        );
        Ok([&task.sha256, &skill.sha256])
    }

    fn validate_app(
        &self,
        role: BoardApplication,
        artifact: &Artifact,
        installer: &Build,
    ) -> Result<()> {
        let build = &artifact.build;
        ensure!(
            artifact.executable && build.platform == Some(Platform::LinuxAarch64),
            "board application must be a Linux AArch64 executable"
        );
        ensure!(
            build.repository.as_deref() == Some(ONBOARD_REPOSITORY)
                && build.source_commit == installer.source_commit,
            "board application must come from the same Onboard source as the installer"
        );
        if let (Some(application_tree), Some(installer_tree)) =
            (&build.source_tree, &installer.source_tree)
        {
            ensure!(
                application_tree == installer_tree,
                "board application source tree differs from the Onboard installer source tree"
            );
        }
        let expected = match role {
            BoardApplication::RealtimeRelay => {
                ensure!(
                    artifact.id == REALTIME_RELAY
                        && build.contract_version == REALTIME_RELAY_WIRE
                        && artifact.config_version.as_deref() == Some(REALTIME_RELAY_PROFILE)
                        && matches!(artifact.config_entry, Some(ConfigEntry::Native)),
                    "Realtime relay requires its native application and configuration contract"
                );
                Vec::new()
            }
            BoardApplication::Recorder => vec![
                &self.hardware_sdk()?.sha256,
                &self.robot_control_sdk()?.sha256,
            ],
            BoardApplication::Console | BoardApplication::Task => {
                let mut inputs = self.skill_sdk_pair()?.to_vec();
                if matches!(role, BoardApplication::Console) {
                    inputs.extend([
                        &self.hardware_sdk()?.sha256,
                        &self.robot_control_sdk()?.sha256,
                    ]);
                }
                inputs
            }
        };
        ensure!(
            build.sdk_inputs.len() == expected.len()
                && expected
                    .into_iter()
                    .all(|sha256| build.sdk_inputs.contains(sha256)),
            "board application has incorrect SDK inputs"
        );
        Ok(())
    }
}

impl SdkPin {
    fn validate(&self, layer: &str) -> Result<()> {
        let valid_source = match layer {
            "hardware-interface" => {
                self.build.cargo_package.as_deref() == Some(HARDWARE_SDK)
                    && self.asset == format!("{HARDWARE_SDK}-{}.crate", self.build.version)
            }
            "robot-control" => self.build.repository.as_deref() == Some(ROBOT_CONTROL_REPOSITORY),
            "skill-execution" => {
                self.build.repository.as_deref() == Some(SKILL_EXECUTION_REPOSITORY)
            }
            _ => false,
        };
        ensure!(valid_source, "invalid archive source for the {layer} SDK");
        ensure!(
            self.build.platform.is_none(),
            "SDK requires a platform-independent build record"
        );
        ensure!(
            self.asset.len() <= 128
                && self
                    .asset
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && self
                    .asset
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
            "invalid SDK asset filename {:?}",
            self.asset
        );
        self.build.validate()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub release: Release,
    pub archive_sha256: String,
    pub build_records_sha256: String,
}

impl Manifest {
    pub fn validate(&self) -> Result<()> {
        self.release.validate()?;
        ensure_hex(&self.build_records_sha256, 64).context("invalid build records SHA-256")?;
        ensure_hex(&self.archive_sha256, 64).context("invalid Board Runtime archive SHA-256")
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Package<B = Build> {
    pub artifacts: Vec<Artifact<B>>,
}

impl Package {
    pub fn artifact(&self, id: &str) -> Option<&Artifact> {
        self.artifacts.iter().find(|artifact| artifact.id == id)
    }

    pub(crate) fn is_s2_host(&self, launcher: &Artifact) -> Result<bool> {
        let entry = match &launcher.config_entry {
            Some(ConfigEntry::Artifact(id)) => self.artifact(id),
            _ => None,
        };
        let skill_script = entry.is_some_and(|entry| {
            entry.build.repository.as_deref() == Some(SKILL_EXECUTION_REPOSITORY)
                && entry.executable
                && entry.build.platform.is_none()
        });
        let host_profile = launcher.config_version.as_deref() == Some(S2_HOST_PROFILE);
        if !skill_script && !host_profile {
            return Ok(false);
        }
        ensure!(
            skill_script
                && host_profile
                && entry.is_some_and(|entry| {
                    entry.build.contract_version == S2_HOST_PROFILE
                        && entry.config_version.is_none()
                })
                && launcher.executable
                && launcher.build.repository.as_deref() == Some("nodejs/node")
                && launcher.build.platform == Some(Platform::LinuxAarch64),
            "invalid S2 Host contract for {:?}",
            launcher.id
        );
        Ok(true)
    }

    fn validate(&self, sdks: &SdkPins) -> Result<()> {
        let installer = self
            .artifact(INSTALLER)
            .context("Board Runtime lacks the Onboard installer")?;
        let mut ids = BTreeSet::new();
        let mut paths = BTreeSet::new();
        let mut media_builds = BTreeSet::new();
        let mut hardware_release = None;
        for artifact in &self.artifacts {
            artifact
                .validate()
                .with_context(|| format!("invalid artifact {:?}", artifact.id))?;
            ensure!(
                artifact.build.policy_asset.is_none()
                    || (!artifact.executable && artifact.config_version.is_none()),
                "imported policy assets must be Board Runtime data files"
            );
            if let Some(ConfigEntry::Artifact(entry)) = &artifact.config_entry {
                ensure!(
                    entry != &artifact.id && self.artifact(entry).is_some(),
                    "configuration entry for {:?} must name another artifact in the package",
                    artifact.id
                );
            }
            self.is_s2_host(artifact)?;
            let application = artifact.board_application();
            let board_control = artifact.is_board_control();
            let skill = artifact.is_skill_provider();
            let media = artifact.media_provider()?;
            ensure!(
                !skill || (application.is_none() && !board_control),
                "artifact {:?} cannot declare both its reserved role and the Skill Runtime role",
                artifact.id
            );
            let sdk_inputs = if artifact.id == INSTALLER {
                ensure!(
                    artifact.build.sdk_inputs.is_empty(),
                    "Board installer has no SDK build inputs"
                );
                Ok(())
            } else if let Some(role) = application {
                sdks.validate_app(role, artifact, &installer.build)
            } else if board_control {
                ensure!(
                    artifact.build.repository.as_deref() == Some(ROBOT_CONTROL_REPOSITORY),
                    "Board Control {:?} must come from {ROBOT_CONTROL_REPOSITORY}",
                    artifact.id
                );
                ensure!(
                    artifact.build.role.as_deref() == Some(artifact.id.as_str())
                        && artifact.build.source_tree.is_some(),
                    "Board Control {:?} requires a matching supplier role and source tree",
                    artifact.id
                );
                ensure!(
                    artifact.build.contract_version == BOARD_CONTROL_CONTRACT,
                    "Board Control {:?} requires contract {BOARD_CONTROL_CONTRACT}",
                    artifact.id
                );
                ensure!(
                    artifact.executable
                        && artifact.build.platform == Some(Platform::LinuxAarch64)
                        && artifact.config_version.as_deref() == Some(BOARD_CONTROL_PROFILE)
                        && matches!(artifact.config_entry, Some(ConfigEntry::Native)),
                    "Board Control {:?} requires a Linux AArch64 executable and native {BOARD_CONTROL_PROFILE} configuration",
                    artifact.id
                );
                sdks.validate_board_control_inputs(artifact)
            } else if artifact.id == ATTITUDE || media.is_some() {
                let hardware = sdks.hardware_sdk()?;
                let release = artifact
                    .build
                    .hardware_release_sha256
                    .as_deref()
                    .context("Board Hardware Interface provider has no approved release")?;
                let identity = (release, artifact.build.version.as_str());
                ensure!(
                    *hardware_release.get_or_insert(identity) == identity,
                    "Board Hardware Interface providers must come from the same approved release"
                );
                ensure!(
                    artifact.build.sdk_inputs.as_slice() == [hardware.sha256.as_str()],
                    "Board Hardware Interface provider requires the selected Hardware Interface SDK"
                );
                Ok(())
            } else if skill {
                ensure!(
                    artifact.executable
                        && artifact.build.platform == Some(Platform::LinuxAarch64)
                        && artifact.config_version.as_deref() == Some(SKILL_RUNTIME_PROFILE)
                        && matches!(artifact.config_entry, Some(ConfigEntry::Native)),
                    "Skill Runtime {:?} requires a Linux AArch64 executable and native {SKILL_RUNTIME_PROFILE} configuration",
                    artifact.id
                );
                sdks.validate_control_client_inputs(&artifact.build, SKILL_EXECUTION_REPOSITORY)
            } else {
                sdks.validate_sdk_inputs(&artifact.build)
            };
            sdk_inputs.with_context(|| {
                format!("invalid SDK build input for artifact {:?}", artifact.id)
            })?;
            ensure!(
                media.is_none() || media_builds.insert(&artifact.build.sha256),
                "duplicate media executable for {:?}; configure instances in the profile",
                artifact.id
            );
            ensure!(
                ids.insert(&artifact.id),
                "duplicate artifact {:?}",
                artifact.id
            );
            ensure!(
                paths.insert(artifact.path()),
                "duplicate payload path {:?}",
                artifact.path()
            );
        }
        if let (Some(fleet), Some(gimbal)) =
            (self.artifact(FLEET_CONTROL), self.artifact(GIMBAL_CONTROL))
        {
            ensure!(
                fleet.build.source_commit == gimbal.build.source_commit
                    && fleet.build.source_tree == gimbal.build.source_tree
                    && fleet.build.version == gimbal.build.version
                    && fleet.build.sha256 != gimbal.build.sha256,
                "Board Fleet and Gimbal Control must use the same supplier release"
            );
        }
        for path in &paths {
            for parent in path.ancestors().skip(1) {
                ensure!(
                    !paths.contains(parent),
                    "payload file {:?} is an ancestor of {:?}",
                    parent,
                    path
                );
            }
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact<B = Build> {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    pub build: B,
    pub executable: bool,
    pub config_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) config_entry: Option<ConfigEntry>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ConfigEntry {
    Native,
    Artifact(String),
}

#[derive(Clone, Copy)]
pub(crate) enum MediaProvider {
    Camera,
    Tactile,
}

impl MediaProvider {
    pub(crate) fn version(self) -> &'static str {
        match self {
            Self::Camera => "hwi-camera-config-v1",
            Self::Tactile => "hwi-tactile-config-v2",
        }
    }
}

pub(crate) enum BoardApplication {
    Console,
    Task,
    Recorder,
    RealtimeRelay,
}

impl Artifact {
    pub const HEADER_LEN: usize = 64;

    pub(crate) fn is_board_control(&self) -> bool {
        matches!(self.id.as_str(), FLEET_CONTROL | GIMBAL_CONTROL)
    }

    pub(crate) fn is_policy_service(&self) -> bool {
        matches!(self.id.as_str(), FLEET_CONTROL | ATTITUDE) || self.is_skill_provider()
    }

    pub(crate) fn is_skill_provider(&self) -> bool {
        self.id == SKILL_RUNTIME
            || self.config_version.as_deref() == Some(SKILL_RUNTIME_PROFILE)
            || (self.executable
                && self.build.repository.as_deref() == Some(SKILL_EXECUTION_REPOSITORY)
                && (self.build.platform == Some(Platform::LinuxAarch64)
                    || self.config_version.is_some()))
    }

    pub(crate) fn imported_policy(id: String, build: Build) -> Self {
        Self {
            id,
            path: None,
            build,
            executable: false,
            config_version: None,
            config_entry: None,
        }
    }

    pub fn path(&self) -> &Path {
        Path::new(self.path.as_deref().unwrap_or(&self.id))
    }

    pub(crate) fn media_provider(&self) -> Result<Option<MediaProvider>> {
        let hardware = self.build.hardware_release_sha256.is_some() && self.id != ATTITUDE;
        let wire = match self.build.contract_version.as_str() {
            "ONBCAM01" => Some(MediaProvider::Camera),
            "ONBTAC01" => Some(MediaProvider::Tactile),
            _ => None,
        };
        let known_config = [MediaProvider::Camera, MediaProvider::Tactile]
            .iter()
            .any(|kind| self.config_version.as_deref() == Some(kind.version()));
        if !(hardware || wire.is_some() || known_config) {
            return Ok(None);
        }
        let media =
            wire.with_context(|| format!("unknown media provider wire for {:?}", self.id))?;
        ensure!(
            hardware
                && self.executable
                && self.config_entry.is_none()
                && self.build.platform == Some(Platform::LinuxAarch64)
                && self.config_version.as_deref() == Some(media.version()),
            "invalid media provider contract for {:?}",
            self.id
        );
        Ok(Some(media))
    }

    pub(crate) fn board_application(&self) -> Option<BoardApplication> {
        if self.id == REALTIME_RELAY
            || self.build.contract_version == REALTIME_RELAY_WIRE
            || self.config_version.as_deref() == Some(REALTIME_RELAY_PROFILE)
        {
            return Some(BoardApplication::RealtimeRelay);
        }
        match self.id.as_str() {
            CONSOLE => Some(BoardApplication::Console),
            "onboard-task" => Some(BoardApplication::Task),
            RECORDER => Some(BoardApplication::Recorder),
            _ => None,
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.build.cargo_package.is_none(),
            "a standalone SDK archive cannot be a Board Runtime artifact"
        );
        ensure!(
            valid_launch_id(&self.id),
            "artifact ID must have 1 to 64 lowercase letters, digits or hyphens"
        );
        if let Some(path) = &self.path {
            ensure!(
                path.split('/').all(|part| {
                    !part.is_empty()
                        && !matches!(part, "." | "..")
                        && part
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
                }),
                "invalid relative payload path {path:?}"
            );
        }
        if self.id == ATTITUDE
            || self.build.contract_version == ATTITUDE_WIRE
            || self.config_version.as_deref() == Some(ATTITUDE_PROFILE)
        {
            ensure!(
                self.id == ATTITUDE
                    && self.build.hardware_release_sha256.is_some()
                    && self.build.contract_version == ATTITUDE_WIRE
                    && self.config_version.as_deref() == Some(ATTITUDE_PROFILE)
                    && self.config_entry.is_none()
                    && self.executable
                    && self.build.platform == Some(Platform::LinuxAarch64),
                "invalid HWI body attitude provider contract for {:?}",
                self.id
            );
        }
        if self.id == INSTALLER {
            ensure!(
                self.build.repository.as_deref() == Some(ONBOARD_REPOSITORY)
                    && self.executable
                    && self.config_version.is_none()
                    && self.path() == Path::new(INSTALLER),
                "expected the executable Onboard installer at the payload root without provider configuration"
            );
            ensure!(
                self.build.contract_version == INSTALLER_CONTRACT,
                "Onboard installer requires build contract {INSTALLER_CONTRACT}"
            );
        }
        if let Some(version) = &self.config_version {
            ensure!(!version.trim().is_empty(), "configuration version is empty");
        }
        ensure!(
            self.config_entry.is_none() || (self.executable && self.config_version.is_some()),
            "configuration entry requires an executable with a configuration version"
        );
        self.build.validate()
    }

    pub fn mode(&self) -> u32 {
        if self.executable { 0o755 } else { 0o644 }
    }

    pub fn validate_payload_header(&self, header: &[u8]) -> Result<()> {
        ensure!(
            self.id != INSTALLER || header.starts_with(b"\x7fELF"),
            "Onboard installer requires a native ELF image"
        );
        ensure!(
            self.board_application().is_none() || header.starts_with(b"\x7fELF"),
            "board application requires a native ELF image"
        );
        ensure!(
            self.id != ATTITUDE || header.starts_with(b"\x7fELF"),
            "body attitude provider requires a native ELF image"
        );
        ensure!(
            self.media_provider()?.is_none() || header.starts_with(b"\x7fELF"),
            "media provider requires a native ELF image"
        );
        ensure!(
            !self.is_board_control() || header.starts_with(b"\x7fELF"),
            "Board Control requires a native ELF image"
        );
        if header.starts_with(b"\x7fELF") {
            ensure!(
                header.len() == Self::HEADER_LEN
                    && header[4..7] == [2, 1, 1]
                    && matches!(header[7], 0 | 3)
                    && header[20..24] == [1, 0, 0, 0]
                    && u16::from_le_bytes([header[52], header[53]]) == Self::HEADER_LEN as u16,
                "expected a 64-bit little-endian Linux ELF header"
            );
            let platform = self
                .build
                .platform
                .context("ELF artifact requires an explicit platform")?;
            let machine = u16::from_le_bytes([header[18], header[19]]);
            ensure!(
                machine == 183,
                "ELF machine {machine} differs from declared platform {platform:?}"
            );
            if self.executable {
                let kind = u16::from_le_bytes([header[16], header[17]]);
                ensure!(
                    matches!(kind, 2 | 3),
                    "ELF artifact is not an executable image"
                );
            }
        } else if self.executable {
            let line = header
                .split(|byte| *byte == b'\n')
                .next()
                .unwrap_or_default();
            let interpreter = line
                .strip_prefix(b"#!")
                .and_then(|line| {
                    line.trim_ascii_start()
                        .split(u8::is_ascii_whitespace)
                        .next()
                })
                .unwrap_or_default();
            ensure!(
                interpreter.starts_with(b"/") && interpreter.len() > 1,
                "executable artifact requires a Linux ELF or an absolute script interpreter"
            );
        }
        Ok(())
    }
}

pub(crate) fn valid_launch_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

pub fn ensure_hex(value: &str, length: usize) -> Result<()> {
    ensure!(
        value.len() == length
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "expected {length} lowercase hexadecimal digits"
    );
    Ok(())
}

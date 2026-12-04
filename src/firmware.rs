// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::contract::ensure_hex;

// This path is written by the Linux Firmware rootfs finalizer.
pub const INSTALLED_MANIFEST: &str = "/usr/lib/mimic/linux-firmware.json";
const MANIFEST_SCHEMA: &str = "mimic.linux-firmware.v1";
pub const GIMBAL_MANIFEST: &str = "manifest.json";
pub const GIMBAL_IMAGE: &str = "gimbal_runtime.bin";
pub const GIMBAL_PROTOCOL: &str = "gimbal-protocol.tar";

pub fn pair_sha256(
    robot: &str,
    linux: &LinuxFirmwarePin,
    gimbal: &GimbalFirmwarePin,
) -> Result<String> {
    let identity = serde_json::to_vec(&(robot, &linux.target, &gimbal.board))?;
    Ok(format!("{:x}", Sha256::digest(identity)))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinuxFirmwarePin {
    target: String,
    version: String,
    source_commit: String,
    manifest_sha256: String,
}

#[derive(Deserialize)]
struct ProviderManifest {
    schema: String,
    target: String,
    version: String,
    firmware_commit: String,
    kernel_release: String,
}

#[derive(Serialize)]
pub struct LinuxFirmwareIdentity {
    target: String,
    version: String,
    source_commit: String,
    manifest_sha256: String,
    kernel_release: String,
}

impl LinuxFirmwarePin {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.target.trim().is_empty(),
            "Linux Firmware target is empty"
        );
        ensure!(
            !self.version.trim().is_empty(),
            "Linux Firmware version is empty"
        );
        ensure_hex(&self.source_commit, 40).context("invalid Linux Firmware source commit")?;
        ensure_hex(&self.manifest_sha256, 64).context("invalid Linux Firmware manifest SHA-256")
    }

    pub fn verify_manifest(&self, bytes: &[u8]) -> Result<LinuxFirmwareIdentity> {
        let sha256 = format!("{:x}", Sha256::digest(bytes));
        ensure!(
            sha256 == self.manifest_sha256,
            "Linux Firmware manifest SHA-256 differs"
        );
        let actual: ProviderManifest =
            serde_json::from_slice(bytes).context("parse Linux Firmware manifest")?;
        ensure!(
            actual.schema == MANIFEST_SCHEMA,
            "unsupported Linux Firmware manifest schema {:?}",
            actual.schema
        );
        for (field, expected, value) in [
            ("target", &self.target, &actual.target),
            ("version", &self.version, &actual.version),
            (
                "source commit",
                &self.source_commit,
                &actual.firmware_commit,
            ),
        ] {
            ensure!(
                expected == value,
                "Linux Firmware {field} differs, expected {expected:?}, observed {value:?}"
            );
        }
        ensure!(
            !actual.kernel_release.trim().is_empty(),
            "Linux Firmware kernel release is empty"
        );
        Ok(LinuxFirmwareIdentity {
            target: actual.target,
            version: actual.version,
            source_commit: actual.firmware_commit,
            manifest_sha256: sha256,
            kernel_release: actual.kernel_release,
        })
    }

    pub fn verify_running(&self, bytes: &[u8]) -> Result<LinuxFirmwareIdentity> {
        let firmware = self.verify_manifest(bytes)?;
        let running = rustix::system::uname();
        let running_release = running
            .release()
            .to_str()
            .context("running kernel release is not UTF-8")?;
        ensure!(
            running_release == firmware.kernel_release,
            "running kernel release {running_release:?} differs from Linux Firmware manifest {:?}",
            firmware.kernel_release
        );
        Ok(firmware)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GimbalFirmwarePin {
    board: String,
    version: String,
    source_commit: String,
    profile_sha256: String,
    image_sha256: String,
    protocol_sha256: String,
    manifest_sha256: String,
}

#[derive(Deserialize)]
struct GimbalManifest {
    schema_version: u32,
    board: String,
    version: String,
    source: GimbalSource,
    profile_kind: String,
    profile_sha256: String,
    artifacts: GimbalArtifacts,
}

#[derive(Deserialize)]
struct GimbalSource {
    commit: String,
    dirty: bool,
}

#[derive(Deserialize)]
struct GimbalArtifacts {
    #[serde(rename = "gimbal_runtime.bin")]
    image: String,
    #[serde(rename = "gimbal-protocol.tar")]
    protocol: String,
}

impl GimbalFirmwarePin {
    pub(crate) fn version(&self) -> &str {
        &self.version
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.board.trim().is_empty(),
            "Gimbal Firmware board is empty"
        );
        ensure!(
            !self.version.trim().is_empty(),
            "Gimbal Firmware version is empty"
        );
        ensure_hex(&self.source_commit, 40).context("invalid Gimbal Firmware source commit")?;
        for (field, digest) in [
            ("profile", &self.profile_sha256),
            ("image", &self.image_sha256),
            ("protocol", &self.protocol_sha256),
            ("manifest", &self.manifest_sha256),
        ] {
            ensure_hex(digest, 64)
                .with_context(|| format!("invalid Gimbal Firmware {field} SHA-256"))?;
        }
        Ok(())
    }

    pub fn verify_package(&self, bytes: &[u8], image: &str, protocol: &str) -> Result<()> {
        let sha256 = format!("{:x}", Sha256::digest(bytes));
        ensure!(
            sha256 == self.manifest_sha256,
            "Gimbal Firmware manifest SHA-256 differs"
        );
        let actual: GimbalManifest =
            serde_json::from_slice(bytes).context("parse Gimbal Firmware manifest")?;
        ensure!(
            actual.schema_version == 1,
            "unsupported Gimbal Firmware manifest schema {}",
            actual.schema_version
        );
        ensure!(
            actual.profile_kind == "machine",
            "Gimbal Firmware requires a machine profile"
        );
        ensure!(
            !actual.source.dirty,
            "Gimbal Firmware requires a clean source tree"
        );
        for (field, expected, value) in [
            ("board", &self.board, &actual.board),
            ("version", &self.version, &actual.version),
            ("source commit", &self.source_commit, &actual.source.commit),
            (
                "profile SHA-256",
                &self.profile_sha256,
                &actual.profile_sha256,
            ),
            ("image SHA-256", &self.image_sha256, &actual.artifacts.image),
            (
                "protocol SHA-256",
                &self.protocol_sha256,
                &actual.artifacts.protocol,
            ),
        ] {
            ensure!(
                expected == value,
                "Gimbal Firmware {field} differs, expected {expected:?}, observed {value:?}"
            );
        }
        ensure!(
            self.image_sha256 == image,
            "Gimbal Firmware image file SHA-256 differs"
        );
        ensure!(
            self.protocol_sha256 == protocol,
            "Gimbal Firmware protocol file SHA-256 differs"
        );
        Ok(())
    }
}

// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

mod contract;
mod profile;
mod release;

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "Assemble and install the MimicVerse Board Runtime")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Build the Board Runtime archive and manifest from pinned local inputs.
    Assemble {
        #[arg(long)]
        lock: PathBuf,
        #[arg(long)]
        inputs: PathBuf,
        #[arg(long)]
        sdk_inputs: PathBuf,
        #[arg(long)]
        build_records: PathBuf,
        #[arg(long)]
        build_records_sha256: String,
        #[arg(long)]
        output: PathBuf,
    },
    /// Verify and install one package with an explicit profile.
    Install {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        archive: PathBuf,
        #[arg(long)]
        profile: PathBuf,
        #[arg(long)]
        destination: PathBuf,
    },
    /// Verify an installed package and report its identity.
    Inspect {
        #[arg(long)]
        installation: PathBuf,
    },
    /// Manage a compatible external policy on an approved target.
    Policy {
        #[command(subcommand)]
        command: PolicyCommand,
    },
    /// Verify the pinned installation and execute one installed provider.
    Exec {
        #[arg(
            long,
            required_unless_present = "activation",
            conflicts_with = "activation"
        )]
        installation: Option<PathBuf>,
        /// Read the installation and both launch pins from one activation file.
        #[arg(long)]
        activation: Option<PathBuf>,
        #[arg(
            long,
            required_unless_present = "activation",
            conflicts_with = "activation"
        )]
        manifest_sha256: Option<String>,
        #[arg(
            long,
            required_unless_present = "activation",
            conflicts_with = "activation"
        )]
        profile_sha256: Option<String>,
        /// Select an installed artifact or a media instance from the approved profile.
        #[arg(long)]
        artifact: String,
        /// Prepare the approved BMI088 pair before starting its managed provider.
        #[arg(long, requires = "activation")]
        prepare_attitude: bool,
        #[arg(
            last = true,
            help = "Arguments for an artifact without profile configuration"
        )]
        arguments: Vec<OsString>,
    },
}

#[derive(Subcommand)]
enum PolicyCommand {
    /// Verify, install, and activate a policy export or a pinned Board Runtime release.
    Deploy {
        #[arg(
            required_unless_present = "manifest",
            conflicts_with = "manifest",
            requires = "mode"
        )]
        export: Option<PathBuf>,
        #[arg(long)]
        target: String,
        #[arg(long, requires = "export")]
        mode: Option<String>,
        #[arg(long, requires_all = ["archive", "profile", "manifest_sha256", "profile_sha256"])]
        manifest: Option<PathBuf>,
        #[arg(long, requires = "manifest")]
        archive: Option<PathBuf>,
        #[arg(long, requires = "manifest")]
        profile: Option<PathBuf>,
        #[arg(long, requires = "manifest")]
        manifest_sha256: Option<String>,
        #[arg(long, requires = "manifest")]
        profile_sha256: Option<String>,
    },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Assemble {
            lock,
            inputs,
            sdk_inputs,
            build_records,
            build_records_sha256,
            output,
        } => release::assemble(
            &lock,
            &inputs,
            &sdk_inputs,
            (&build_records, &build_records_sha256),
            &output,
        ),
        Command::Install {
            manifest,
            archive,
            profile,
            destination,
        } => release::install(&manifest, &archive, &profile, &destination),
        Command::Inspect { installation } => release::inspect(&installation),
        Command::Policy {
            command:
                PolicyCommand::Deploy {
                    export,
                    target,
                    mode,
                    manifest,
                    archive,
                    profile,
                    manifest_sha256,
                    profile_sha256,
                },
        } => match export {
            Some(export) => {
                release::policy::deploy(&export, &target, &mode.context("missing policy mode")?)
            }
            None => release::policy::deploy_release(
                &target,
                &manifest.context("missing release manifest")?,
                &archive.context("missing release archive")?,
                &profile.context("missing release profile")?,
                &manifest_sha256.context("missing release manifest SHA-256")?,
                &profile_sha256.context("missing release profile SHA-256")?,
            ),
        },
        Command::Exec {
            installation,
            activation,
            manifest_sha256,
            profile_sha256,
            artifact,
            prepare_attitude,
            arguments,
        } => {
            let launch = match &activation {
                Some(file) => release::Launch::read(file)?,
                None => release::Launch::new(
                    installation.context("missing installation")?,
                    manifest_sha256.context("missing manifest SHA-256")?,
                    profile_sha256.context("missing profile SHA-256")?,
                ),
            };
            release::exec(
                &launch,
                activation.as_deref(),
                &artifact,
                prepare_attitude,
                &arguments,
            )
        }
    }
}

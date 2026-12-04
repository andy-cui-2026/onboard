// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

mod wire;

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::extract;
use wire::{Endpoint, Grant, Receipt, Request, Response};

const MAX_PROFILE_BYTES: u64 = 128 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    scope: Scope,
    producers: BTreeMap<String, Endpoint>,
    asset_service: Option<Endpoint>,
    receiver: Endpoint,
    staging_directory: PathBuf,
    max_staging_bytes: u64,
    io_timeout_ms: u64,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Scope {
    experience_id: String,
    source_sha256: String,
    destination: String,
    purpose: String,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Shard {
    topic: String,
    sha256: String,
    bytes: u64,
}

struct Staged {
    shard: Shard,
    file: PathBuf,
    producer: Endpoint,
}

#[derive(Serialize)]
struct Manifest<'a> {
    scope: &'a Scope,
    shards: Vec<&'a Shard>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Delivered { receipt: Receipt },
    Paused,
    NoAuthorizedData,
    PendingReconciliation { manifest_sha256: String },
}

impl Outcome {
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Delivered { .. } => ExitCode::SUCCESS,
            _ => ExitCode::from(75),
        }
    }
}

pub fn run(profile_path: &Path, source: &Path) -> Result<Outcome> {
    let mut data = Vec::new();
    File::open(profile_path)?
        .take(MAX_PROFILE_BYTES + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= MAX_PROFILE_BYTES,
        "Export profile is too large"
    );
    let profile: Profile = serde_json::from_slice(&data).context("Read export profile")?;
    let scope = &profile.scope;
    ensure!(
        [&scope.experience_id, &scope.destination, &scope.purpose]
            .iter()
            .all(|value| !value.trim().is_empty())
            && !profile.producers.is_empty(),
        "Export scope and producer topics must be configured"
    );
    ensure!(
        profile.staging_directory.is_absolute()
            && profile.max_staging_bytes > 0
            && profile.io_timeout_ms > 0,
        "Invalid export staging directory or bounds"
    );
    ensure!(
        profile
            .producers
            .values()
            .all(|producer| producer.socket != profile.receiver.socket)
            && profile
                .asset_service
                .as_ref()
                .is_none_or(|asset| asset.socket != profile.receiver.socket
                    && profile
                        .producers
                        .values()
                        .all(|producer| producer.socket != asset.socket)),
        "Export authority and receiver endpoints must be distinct"
    );

    // The local lock only serializes this scope. Delivery state lives at the receiver.
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(
            profile
                .staging_directory
                .join(format!("{}.lock", json_digest(scope)?)),
        )?;
    lock.try_lock().context("Another export owns this scope")?;
    let scratch = tempfile::tempdir_in(&profile.staging_directory)?;
    let snapshot = scratch.path().join("source.mcap");
    let mut source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(source)?;
    ensure!(
        source.metadata()?.is_file(),
        "Export source must be a regular file"
    );
    let (source_bytes, source_digest) = copy_and_digest(
        (&mut source).take(profile.max_staging_bytes),
        File::create(&snapshot)?,
    )?;
    ensure!(
        source.read(&mut [0])? == 0,
        "Export source exceeds staging budget"
    );
    ensure!(
        source_digest == scope.source_sha256,
        "Experience source digest mismatch"
    );

    let remaining = Cell::new(profile.max_staging_bytes - source_bytes);
    let files: Vec<_> = (0..profile.producers.len())
        .map(|index| scratch.path().join(format!("{index}.mcap")))
        .collect();
    extract::extract(
        &snapshot,
        profile
            .producers
            .keys()
            .map(String::as_str)
            .zip(files.iter().map(PathBuf::as_path)),
        Some(&remaining),
    )?;

    let mut staged = Vec::new();
    for ((topic, producer), file) in profile.producers.into_iter().zip(files) {
        let (bytes, sha256) = copy_and_digest(File::open(&file)?, io::sink())?;
        let shard = Shard {
            topic,
            sha256,
            bytes,
        };
        staged.push(Staged {
            shard,
            file,
            producer,
        });
    }

    let timeout = Duration::from_millis(profile.io_timeout_ms);
    let mut candidates = staged.iter().collect::<Vec<_>>();
    let mut awaiting_receipt = None;
    'reconcile: loop {
        let Some(selected) = select(scope, &candidates, profile.asset_service.as_ref(), timeout)
        else {
            return Ok(awaiting_receipt.unwrap_or(Outcome::Paused));
        };
        candidates = selected;
        let manifest = Manifest {
            scope,
            shards: candidates.iter().map(|item| &item.shard).collect(),
        };
        let hash = json_digest(&manifest)?;
        let pending = || Outcome::PendingReconciliation {
            manifest_sha256: hash.clone(),
        };
        let reply = profile.receiver.request(
            timeout,
            Request::Begin {
                manifest: &manifest,
                manifest_sha256: &hash,
            },
        );
        let Ok(Response::Active {
            transfer,
            manifest_sha256,
            present,
            receipt,
        }) = reply
        else {
            return Ok(pending());
        };
        ensure!(
            !transfer.is_empty() && manifest_sha256 == hash,
            "Unexpected active export"
        );
        let confirmed: BTreeSet<_> = present.iter().map(String::as_str).collect();
        ensure!(
            confirmed.len() == present.len()
                && confirmed
                    .iter()
                    .all(|digest| manifest.shards.iter().any(|shard| shard.sha256 == *digest)),
            "Receiver confirmed a shard outside the active manifest"
        );
        // Keep only what this invocation learned from the receiver for the active manifest.
        awaiting_receipt = (!confirmed.is_empty() && receipt.is_none()).then(pending);
        if candidates.is_empty() {
            ensure!(receipt.is_none(), "Receiver confirmed an empty export");
            return Ok(Outcome::NoAuthorizedData);
        }
        if let Some(receipt) = receipt {
            ensure!(
                confirmed.len() == manifest.shards.len(),
                "Receiver returned an incomplete receipt"
            );
            let Some(selected) =
                select(scope, &candidates, profile.asset_service.as_ref(), timeout)
            else {
                return Ok(Outcome::Paused);
            };
            if selected.len() < candidates.len() {
                candidates = selected;
                continue;
            }
            return delivered(receipt, scope, &transfer, &hash);
        }

        for item in &candidates {
            if confirmed.contains(item.shard.sha256.as_str()) {
                continue;
            }
            let shard = &item.shard;
            let Ok(mut connection) = profile.receiver.open(
                timeout,
                Request::Put {
                    transfer: &transfer,
                    manifest_sha256: &hash,
                    sha256: &shard.sha256,
                },
            ) else {
                return Ok(pending());
            };
            let Ok(Response::Ready {
                transfer: active,
                manifest_sha256,
                sha256,
            }) = connection.response()
            else {
                return Ok(pending());
            };
            ensure!(
                active == transfer && manifest_sha256 == hash && sha256 == shard.sha256,
                "Unexpected upload acceptance"
            );

            let Some(selected) =
                select(scope, &candidates, profile.asset_service.as_ref(), timeout)
            else {
                return Ok(awaiting_receipt.unwrap_or(Outcome::Paused));
            };
            if selected.len() < candidates.len() {
                candidates = selected;
                continue 'reconcile;
            }
            if connection
                .send_file(&mut File::open(&item.file)?, shard.bytes)
                .is_err()
            {
                return Ok(pending());
            }
            let Ok(Response::Stored {
                transfer: active,
                manifest_sha256,
                sha256,
            }) = connection.response()
            else {
                return Ok(pending());
            };
            ensure!(
                active == transfer && manifest_sha256 == hash && sha256 == shard.sha256,
                "Unexpected stored shard"
            );
            awaiting_receipt = Some(pending());
        }
        let Some(selected) = select(scope, &candidates, profile.asset_service.as_ref(), timeout)
        else {
            return Ok(awaiting_receipt.unwrap_or(Outcome::Paused));
        };
        if selected.len() < candidates.len() {
            candidates = selected;
            continue;
        }
        let Ok(Response::Complete { receipt }) = profile.receiver.request(
            timeout,
            Request::Complete {
                transfer: &transfer,
                manifest_sha256: &hash,
            },
        ) else {
            return Ok(pending());
        };
        return delivered(receipt, scope, &transfer, &hash);
    }
}

fn select<'a>(
    scope: &Scope,
    items: &[&'a Staged],
    asset: Option<&Endpoint>,
    timeout: Duration,
) -> Option<Vec<&'a Staged>> {
    let mut selected = Vec::new();
    for &item in items {
        let Some(personal_data) = permit(&item.producer, scope, &item.shard, timeout)? else {
            continue;
        };
        if !personal_data || permit(asset?, scope, &item.shard, timeout)?.is_some() {
            selected.push(item);
        }
    }
    Some(selected)
}

fn permit(
    endpoint: &Endpoint,
    scope: &Scope,
    shard: &Shard,
    timeout: Duration,
) -> Option<Option<bool>> {
    let Response::Decision {
        scope: returned,
        shard: observed,
        grant,
    } = endpoint
        .request(timeout, Request::Authorize { scope, shard })
        .ok()?
    else {
        return None;
    };
    if &returned != scope || &observed != shard {
        return None;
    }
    match grant {
        Grant::Allow { personal_data } => Some(Some(personal_data)),
        Grant::Deny => Some(None),
        Grant::Unavailable => None,
    }
}

fn delivered(receipt: Receipt, scope: &Scope, transfer: &str, hash: &str) -> Result<Outcome> {
    if &receipt.scope != scope || receipt.transfer != transfer || receipt.manifest_sha256 != hash {
        bail!("Receiver receipt does not confirm the active export manifest");
    }
    Ok(Outcome::Delivered { receipt })
}

fn json_digest(value: &impl Serialize) -> Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&serde_json::to_value(value)?)?)
    ))
}

fn copy_and_digest(mut source: impl Read, mut destination: impl Write) -> Result<(u64, String)> {
    let mut bytes = 0;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = match source.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            count => count?,
        };
        if count == 0 {
            return Ok((bytes, format!("{:x}", digest.finalize())));
        }
        destination.write_all(&buffer[..count])?;
        digest.update(&buffer[..count]);
        bytes += count as u64;
    }
}

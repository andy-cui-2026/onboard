// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    num::NonZeroUsize,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use onboard_operator_client::unix_socket;
use onboard_realtime_wire::{
    Command, FRAME_LIMIT, IMAGE_LIMIT, Image, Motion, Resolution, Resolve, Ticket, VERSION,
};
use onboard_task_query::ORIGINAL_ID_LIMIT;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub(super) struct Config<'a> {
    pub relay: &'a Path,
    pub relay_uid: u32,
    pub directory: &'a Path,
    pub capacity: NonZeroUsize,
    pub retention: Duration,
}

pub(super) struct Turns {
    relay: PathBuf,
    relay_uid: u32,
    directory: PathBuf,
    directory_lock: File,
    capacity: NonZeroUsize,
    retention: Duration,
    clock: Clock,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Turn {
    pub turn: Ticket,
    #[serde(default)]
    pub recovery_only: bool,
}

#[derive(Deserialize)]
struct Retirement {
    retired: bool,
}

struct Clock {
    domain: [u8; 44],
    started: Instant,
}

impl Clock {
    fn open() -> Result<Self> {
        let mut domain = [0; 44];
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        ensure!(boot.trim().len() == 36, "Kernel boot ID is unavailable");
        domain[..36].copy_from_slice(boot.trim().as_bytes());
        domain[36..].copy_from_slice(&fs::metadata("/proc/self/ns/time")?.ino().to_be_bytes());
        Ok(Self {
            domain,
            started: Instant::now(),
        })
    }

    fn now() -> io::Result<u64> {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: The pointer refers to writable storage for one timespec.
        if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Duration::new(now.tv_sec as u64, now.tv_nsec as u32).as_millis() as u64)
    }

    fn write(&self, file: &mut File) -> Result<()> {
        file.write_all(&self.domain)?;
        file.write_all(&Self::now()?.to_be_bytes())?;
        Ok(())
    }

    fn age(&self, file: &mut File) -> Result<Duration> {
        let mut domain = [0; 44];
        let mut created = [0; 8];
        file.read_exact(&mut domain)?;
        file.read_exact(&mut created)?;
        let now = Self::now()?;
        // Allow a full retention period in the new clock domain before reclaiming
        // entries from a prior boot or time namespace.
        Ok(if domain == self.domain {
            Duration::from_millis(now.saturating_sub(u64::from_be_bytes(created)))
        } else {
            self.started.elapsed()
        })
    }
}

impl Turns {
    pub fn open(config: Config<'_>) -> Result<Self> {
        let metadata = fs::symlink_metadata(config.directory)?;
        // SAFETY: geteuid has no arguments or writable memory.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            metadata.is_dir() && metadata.mode() & 0o077 == 0 && metadata.uid() == uid,
            "Realtime request directory must be private and owned by the Console"
        );
        let directory_lock = File::open(config.directory)?;
        // SAFETY: flock borrows the live directory descriptor without taking its ownership.
        if unsafe { libc::flock(directory_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error()).context("Acquire Realtime request directory");
        }
        for entry in fs::read_dir(config.directory)? {
            let entry = entry?;
            if let Some(number) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix('.'))
                .and_then(|name| name.strip_suffix(".pending"))
                && Ticket::try_from(number.to_owned()).is_ok()
            {
                fs::remove_file(entry.path())?;
            }
        }
        directory_lock.sync_all()?;
        Ok(Self {
            relay: config.relay.into(),
            relay_uid: config.relay_uid,
            directory: config.directory.into(),
            directory_lock,
            capacity: config.capacity,
            retention: config.retention,
            clock: Clock::open()?,
        })
    }

    pub fn retained(&self, turn: &Turn) -> Result<Option<Vec<u8>>> {
        let mut file = match File::open(self.path(&turn.turn)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        self.clock.age(&mut file)?;
        let mut bytes = Vec::new();
        file.take(ORIGINAL_ID_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            !bytes.is_empty() && bytes.len() <= ORIGINAL_ID_LIMIT,
            "Invalid retained request"
        );
        // A previous caller may have lost the reply after publishing the entry.
        self.directory_lock.sync_all()?;
        Ok(Some(bytes))
    }

    pub fn has_capacity(&self, deadline: Instant) -> Result<bool> {
        let mut retained = 0;
        let mut expired = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let path = entry?.path();
            if path.extension().and_then(|value| value.to_str()) != Some("request") {
                continue;
            }
            retained += 1;
            if self.clock.age(&mut File::open(&path)?)? >= self.retention
                && let Some(ticket) = path.file_stem().and_then(|value| value.to_str())
                && let Ok(ticket) = Ticket::try_from(ticket.to_owned())
            {
                expired.push((path, ticket));
            }
        }
        for (path, turn) in expired {
            if retained < self.capacity.get() {
                break;
            }
            let result: Retirement = self.exchange(&Command::Retired { turn }, deadline)?;
            if result.retired {
                fs::remove_file(path)?;
                self.directory_lock.sync_all()?;
                retained -= 1;
            }
        }
        Ok(retained < self.capacity.get())
    }

    pub fn resolve(&self, turn: &Turn, deadline: Instant) -> Result<Option<String>> {
        let response: Resolution = self.exchange_frame(
            &Resolve {
                turn: turn.turn.clone(),
            },
            FRAME_LIMIT,
            deadline,
        )?;
        ensure!(
            response.turn.as_str() == turn.turn.as_str(),
            "Realtime relay returned another browser turn"
        );
        Ok(response
            .selection
            .and_then(|selection| match selection.motion {
                Motion::Start { skill_id } => Some(skill_id),
                _ => None,
            }))
    }

    pub(super) fn image(
        &self,
        request: &crate::http_lane::Request<'_>,
        deadline: Instant,
    ) -> crate::http_lane::HttpResponse {
        use crate::http_lane::{json_reply, problem};

        if request.header("Content-Type") != Some("application/json") {
            return problem(400, "A valid Realtime camera request is required.");
        }
        let Ok(request) = serde_json::from_slice::<Image>(&request.body) else {
            return problem(400, "A valid Realtime camera request is required.");
        };
        if request
            .jpeg
            .as_ref()
            .is_some_and(|jpeg| jpeg.len() > IMAGE_LIMIT)
        {
            return problem(413, "The Realtime image exceeds its size limit.");
        }
        match self.exchange::<serde_json::Value>(&Command::Image { request }, deadline) {
            Ok(value) if value["state"] == "rejected" => {
                problem(400, "The Realtime turn cannot accept this image.")
            }
            Ok(value) => json_reply(200, value),
            Err(_) => problem(503, "Realtime camera sharing is unavailable."),
        }
    }

    pub fn exchange<T: DeserializeOwned>(&self, request: &Command, deadline: Instant) -> Result<T> {
        self.exchange_frame(request, request.request_limit(), deadline)
    }

    fn exchange_frame<T: DeserializeOwned>(
        &self,
        request: &impl Serialize,
        request_limit: usize,
        deadline: Instant,
    ) -> Result<T> {
        let mut relay = unix_socket::connect(&self.relay)?;
        ensure!(
            unix_socket::peer_uid(&relay)? == self.relay_uid,
            "Realtime relay peer does not match its configured UID"
        );
        let request = serde_json::to_vec(request)?;
        ensure!(
            request.len() <= request_limit,
            "Realtime relay request exceeds its limit"
        );
        unix_socket::write_until(&mut relay, deadline, VERSION.as_bytes())?;
        unix_socket::write_until(&mut relay, deadline, &(request.len() as u32).to_be_bytes())?;
        unix_socket::write_until(&mut relay, deadline, &request)?;
        let mut version = [0; VERSION.len()];
        unix_socket::read_until(&mut relay, deadline, &mut version)?;
        ensure!(
            version.as_slice() == VERSION.as_bytes(),
            "Unsupported Realtime relay version"
        );
        let mut length = [0; 4];
        unix_socket::read_until(&mut relay, deadline, &mut length)?;
        let length = u32::from_be_bytes(length) as usize;
        ensure!(
            (1..=FRAME_LIMIT).contains(&length),
            "Invalid Realtime relay response length"
        );
        let mut payload = vec![0; length];
        unix_socket::read_until(&mut relay, deadline, &mut payload)?;
        Ok(serde_json::from_slice(&payload)?)
    }

    pub fn retain(&self, turn: &Turn, number: &str, bytes: &[u8]) -> Result<()> {
        ensure!(
            bytes.len() <= ORIGINAL_ID_LIMIT,
            "Prepared Realtime request exceeds its limit"
        );
        let pending = self.directory.join(format!(".{number}.pending"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&pending)?;
        let result = (|| -> Result<()> {
            self.clock.write(&mut file)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::hard_link(&pending, self.path(&turn.turn))?;
            self.directory_lock.sync_all()?;
            Ok(())
        })();
        let cleanup = fs::remove_file(pending);
        result?;
        cleanup?;
        Ok(())
    }

    fn path(&self, ticket: &Ticket) -> PathBuf {
        self.directory.join(format!("{}.request", ticket.as_str()))
    }
}

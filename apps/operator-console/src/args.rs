// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    num::{NonZeroU32, NonZeroUsize},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use onboard_operator_client::{camera, tactile::Config as TactileConfig, tactile::Kind};

use crate::{
    control::Scope,
    http_lane::{Binding, Lane},
};

pub(super) struct CameraPreview<'a> {
    pub config: camera::Config,
    pub stream: &'a str,
    pub sensor: &'a str,
}

pub(super) struct Configuration<'a> {
    pub listen: SocketAddr,
    pub task_endpoint: Option<&'a Path>,
    pub activation_readiness: Option<&'a Path>,
    pub motion_actions: Option<&'a Path>,
    pub realtime_turns: Option<crate::realtime::Config<'a>>,
    pub public_origin: Option<&'a str>,
    pub timeout: Duration,
    pub http_workers: NonZeroUsize,
    pub lanes: Vec<Binding>,
    pub control_scopes: Vec<Scope<'a>>,
    pub idle_timeout: Option<Duration>,
    pub observation: Option<(&'a Path, Option<Duration>)>,
    pub gimbal_observation: Option<(&'a Path, &'a str)>,
    pub head_joints: Option<[&'a str; 3]>,
    pub camera: Option<CameraPreview<'a>>,
    pub tactile_previews: BTreeMap<&'a str, CameraPreview<'a>>,
    pub tactile_states: BTreeMap<&'a str, (Kind, TactileConfig)>,
    pub touch_displays: BTreeMap<&'a str, BTreeMap<u8, &'a str>>,
    pub model: Option<&'a Path>,
    pub robot_pose_socket: Option<&'a Path>,
    pub recorder: Option<PathBuf>,
}

pub(super) fn parse(args: &[OsString]) -> Result<Configuration<'_>> {
    let (listen, task_endpoint, timeout, workers, options) = match args {
        [listen, timeout, flag, workers, options @ ..] if flag == "--http-workers" => {
            (listen, None, timeout, workers, options)
        }
        [listen, endpoint, timeout, flag, workers, options @ ..] if flag == "--http-workers" => {
            let endpoint = Path::new(endpoint);
            ensure!(endpoint.is_absolute(), "Task socket path must be absolute");
            (listen, Some(endpoint), timeout, workers, options)
        }
        _ => bail!("{USAGE}"),
    };
    let http_workers: NonZeroUsize = workers
        .to_str()
        .context("HTTP worker count must be text")?
        .parse()
        .context("Invalid HTTP worker count")?;
    let (lane_start_port, options) = match options {
        [flag, first, rest @ ..] if flag == "--http-lane-start-port" => (
            Some(
                first
                    .to_str()
                    .context("HTTP lane start port must be text")?
                    .parse::<u16>()
                    .context("Invalid HTTP lane start port")?,
            ),
            rest,
        ),
        _ => (None, options),
    };
    let (idle_timeout, options) = match options {
        [flag, value, rest @ ..] if flag == "--control-idle-ms" => {
            let idle: NonZeroU32 = value
                .to_str()
                .context("Control idle period must be text")?
                .parse()
                .context("Invalid Control idle period")?;
            (Some(Duration::from_millis(u64::from(idle.get()))), rest)
        }
        _ => (None, options),
    };
    let profile_start = options
        .iter()
        .position(|arg| {
            arg == "--camera-preview"
                || arg == "--tactile-preview"
                || arg == "--tactile-state"
                || arg == "--tactile-electrode"
                || arg == "--robot-preview"
                || arg == "--robot-pose-socket"
                || arg == "--recorder-control"
                || arg == "--head-joints"
                || arg == "--motion-actions"
                || arg == "--realtime-turns"
                || arg == "--public-origin"
                || arg == "--activation-readiness"
        })
        .unwrap_or(options.len());
    let (options, mut previews) = options.split_at(profile_start);
    let mut scopes = Vec::new();
    let mut rest = options;
    while let [flag, name, socket, binding, mode, remaining @ ..] = rest
        && flag == "--control-scope"
    {
        scopes.push(Scope {
            name: name.to_str().context("Control scope must be text")?,
            socket: Path::new(socket),
            binding: binding.to_str().context("Control binding must be text")?,
            mode: mode.to_str().context("Control mode must be text")?,
        });
        rest = remaining;
    }
    let mut observation = None;
    let mut gimbal_observation = None;
    while !rest.is_empty() {
        rest = match rest {
            [flag, path, clock @ ..] if flag == "--observation-socket" && observation.is_none() => {
                let (local_max_age, clock) = match clock {
                    [flag, age, next @ ..] if flag == "--observation-local-max-age-ms" => {
                        let age = age
                            .to_str()
                            .context("Observation max age must be text")?
                            .parse()
                            .context("Invalid observation max age")?;
                        (Some(Duration::from_millis(age)), next)
                    }
                    _ => (None, clock),
                };
                observation = Some((Path::new(path), local_max_age));
                clock
            }
            [flag, path, next @ ..]
                if flag == "--gimbal-observation-socket" && gimbal_observation.is_none() =>
            {
                let scope_binding = scopes
                    .iter()
                    .find(|scope| scope.name == "gimbal")
                    .map(|scope| scope.binding);
                let (binding, next) = match next {
                    [binding, rest @ ..] if !binding.as_encoded_bytes().starts_with(b"--") => {
                        let binding = binding
                            .to_str()
                            .context("Gimbal observation binding must be text")?;
                        ensure!(
                            !binding.trim().is_empty()
                                && scope_binding.is_none_or(|expected| expected == binding),
                            "Gimbal observation binding must match the configured gimbal scope"
                        );
                        (binding, rest)
                    }
                    _ => (
                        scope_binding
                            .context("Specify the expected binding for the Gimbal observation")?,
                        next,
                    ),
                };
                gimbal_observation = Some((Path::new(path), binding));
                next
            }
            _ => bail!("{USAGE}"),
        };
    }
    if !scopes.is_empty() {
        ensure!(
            idle_timeout.is_some(),
            "Set --control-idle-ms for the configured Control scopes"
        );
        ensure!(
            http_workers.get() >= 3,
            "Control requires at least three primary HTTP workers"
        );
    }
    let body_socket = observation.map(|(path, _)| path);
    let gimbal_socket = gimbal_observation.map(|(path, _)| path);
    ensure!(
        (body_socket.is_none() || body_socket != gimbal_socket)
            && scopes
                .iter()
                .all(|scope| Some(scope.socket) != body_socket
                    && Some(scope.socket) != gimbal_socket),
        "Each observation stream requires a separate socket"
    );
    let listen: SocketAddr = listen
        .to_str()
        .context("HTTP address must be text")?
        .parse()
        .context("Invalid HTTP address")?;
    ensure!(
        !listen.ip().is_unspecified()
            && !listen.ip().is_multicast()
            && !matches!(listen, SocketAddr::V4(address) if address.ip().is_broadcast())
            && !matches!(listen, SocketAddr::V6(address)
                if address.scope_id() != 0 || address.ip().to_ipv4_mapped().is_some()),
        "The console requires a concrete unicast HTTP address without a zone"
    );
    ensure!(
        listen.ip().is_loopback() || listen.port() != 0,
        "Set an HTTP port for the board console"
    );
    let timeout = timeout
        .to_str()
        .context("I/O timeout must be text")?
        .parse()
        .context("Invalid I/O timeout")?;
    let timeout = Duration::from_millis(timeout);
    let mut camera = None;
    let mut tactile_previews = BTreeMap::new();
    let mut tactile_states = BTreeMap::new();
    let mut touch_displays = BTreeMap::<&str, BTreeMap<u8, &str>>::new();
    let mut sensory_endpoints = BTreeSet::new();
    let mut model = None;
    let mut robot_pose_socket = None;
    let mut recorder = None;
    let mut head_joints = None;
    let mut motion_actions = None;
    let mut realtime_turns = None;
    let mut public_origin = None;
    let mut activation_readiness = None;
    while !previews.is_empty() {
        previews = match previews {
            [flag, socket, stream, sensor, max_frame, rest @ ..]
                if flag == "--camera-preview" && camera.is_none() =>
            {
                ensure!(
                    sensory_endpoints.insert(Path::new(socket)),
                    "Repeated sensor socket"
                );
                let stream = stream.to_str().context("Camera stream must be text")?;
                let sensor = sensor.to_str().context("Camera sensor must be text")?;
                let config = camera::Config::new(
                    Path::new(socket),
                    stream,
                    sensor,
                    max_frame
                        .to_str()
                        .context("Camera byte limit must be text")?
                        .parse()
                        .context("Invalid camera byte limit")?,
                    timeout,
                )?;
                camera = Some(CameraPreview {
                    config,
                    stream,
                    sensor,
                });
                rest
            }
            [flag, manifest, rest @ ..] if flag == "--robot-preview" && model.is_none() => {
                model = Some(Path::new(manifest));
                rest
            }
            [flag, socket, rest @ ..]
                if flag == "--robot-pose-socket" && robot_pose_socket.is_none() =>
            {
                let path = Path::new(socket);
                ensure!(path.is_absolute(), "Robot pose socket must be absolute");
                robot_pose_socket = Some(path);
                rest
            }
            [flag, side, socket, stream, max_frame, rest @ ..] if flag == "--tactile-preview" => {
                ensure!(
                    sensory_endpoints.insert(Path::new(socket)),
                    "Repeated sensor socket"
                );
                let side = side.to_str().context("Tactile camera side must be text")?;
                let stream = stream
                    .to_str()
                    .context("Tactile camera stream must be text")?;
                let config = camera::Config::tactile(
                    Path::new(socket),
                    stream,
                    side,
                    max_frame
                        .to_str()
                        .context("Tactile camera byte limit must be text")?
                        .parse()
                        .context("Invalid tactile camera byte limit")?,
                    timeout,
                )?;
                ensure!(
                    tactile_previews
                        .insert(
                            side,
                            CameraPreview {
                                config,
                                stream,
                                sensor: side
                            }
                        )
                        .is_none(),
                    "Repeated tactile camera side"
                );
                rest
            }
            [flag, kind, socket, stream, bus, address, rest @ ..] if flag == "--tactile-state" => {
                ensure!(
                    sensory_endpoints.insert(Path::new(socket)),
                    "Repeated sensor socket"
                );
                let kind = kind
                    .to_str()
                    .and_then(onboard_operator_client::tactile::Kind::parse)
                    .context("Invalid tactile source kind")?;
                let stream = stream.to_str().context("Tactile stream must be text")?;
                let config = onboard_operator_client::tactile::Config::new(
                    Path::new(socket),
                    kind,
                    stream,
                    bus.to_str()
                        .context("Tactile I2C bus must be text")?
                        .parse()
                        .context("Invalid tactile I2C bus")?,
                    address
                        .to_str()
                        .context("Tactile I2C address must be text")?
                        .parse()
                        .context("Invalid tactile I2C address")?,
                )?;
                ensure!(
                    tactile_states.insert(stream, (kind, config)).is_none(),
                    "Repeated tactile stream"
                );
                rest
            }
            [flag, stream, index, point, rest @ ..] if flag == "--tactile-electrode" => {
                let stream = stream.to_str().context("Tactile stream must be text")?;
                let index = index
                    .to_str()
                    .context("Electrode index must be text")?
                    .parse()
                    .context("Invalid electrode index")?;
                let point = point
                    .to_str()
                    .filter(|name| !name.is_empty() && name.len() <= 255)
                    .context("Invalid tactile display point")?;
                ensure!(
                    touch_displays
                        .entry(stream)
                        .or_default()
                        .insert(index, point)
                        .is_none(),
                    "Repeated tactile display electrode"
                );
                rest
            }
            [flag, path, rest @ ..] if flag == "--recorder-control" && recorder.is_none() => {
                let path = Path::new(path);
                ensure!(
                    path.is_absolute(),
                    "Recorder control socket path must be absolute"
                );
                recorder = Some(path.to_owned());
                rest
            }
            [flag, path, rest @ ..]
                if flag == "--activation-readiness" && activation_readiness.is_none() =>
            {
                let path = Path::new(path);
                ensure!(
                    path.is_absolute()
                        && path.file_name().is_some()
                        && Some(path) != task_endpoint
                        && !path
                            .components()
                            .any(|component| component == std::path::Component::ParentDir),
                    "Console activation readiness requires a distinct absolute socket path"
                );
                activation_readiness = Some(path);
                rest
            }
            [flag, yaw, pitch, roll, rest @ ..]
                if flag == "--head-joints" && head_joints.is_none() =>
            {
                scopes
                    .iter()
                    .find(|scope| scope.name == "joint")
                    .context("Head axes require a configured joint scope")?;
                let joints = [yaw, pitch, roll].map(|joint| joint.to_str().unwrap_or_default());
                ensure!(
                    joints.iter().all(|name| !name.trim().is_empty())
                        && joints[0] != joints[1]
                        && joints[0] != joints[2]
                        && joints[1] != joints[2],
                    "Head axes require three distinct joint names"
                );
                head_joints = Some(joints);
                rest
            }
            [flag, path, rest @ ..] if flag == "--motion-actions" && motion_actions.is_none() => {
                ensure!(
                    http_workers.get() >= 3,
                    "Motion actions require three primary HTTP workers for task requests, withdrawal and device readback"
                );
                let path = Path::new(path);
                ensure!(
                    path.is_absolute(),
                    "Motion action profile path must be absolute"
                );
                motion_actions = Some(path);
                rest
            }
            [flag, socket, uid, directory, capacity, retention, rest @ ..]
                if flag == "--realtime-turns" && realtime_turns.is_none() =>
            {
                let (relay, directory) = (Path::new(socket), Path::new(directory));
                let relay_uid = uid
                    .to_str()
                    .context("Realtime relay UID must be text")?
                    .parse()?;
                ensure!(
                    relay.is_absolute() && directory.is_absolute() && relay_uid != u32::MAX,
                    "Realtime requires absolute socket and state paths and a relay UID"
                );
                realtime_turns = Some(crate::realtime::Config {
                    relay,
                    relay_uid,
                    directory,
                    capacity: capacity
                        .to_str()
                        .context("Realtime capacity must be text")?
                        .parse()?,
                    retention: Duration::from_millis(
                        retention
                            .to_str()
                            .context("Realtime retention must be text")?
                            .parse::<std::num::NonZeroU64>()?
                            .get(),
                    ),
                });
                rest
            }
            [flag, value, rest @ ..] if flag == "--public-origin" && public_origin.is_none() => {
                let origin = value.to_str().context("Public origin must be text")?;
                ensure!(
                    valid_https_origin(origin),
                    "Public origin must be a canonical HTTPS origin"
                );
                public_origin = Some(origin);
                rest
            }
            _ => bail!("{USAGE}"),
        };
    }
    ensure!(
        touch_displays
            .keys()
            .all(
                |stream| tactile_states.get(stream).is_some_and(|(kind, _)| matches!(
                    kind,
                    onboard_operator_client::tactile::Kind::Touch
                ))
            ),
        "Displayed electrodes require a configured contact stream"
    );
    ensure!(
        task_endpoint.is_some() || (motion_actions.is_none() && activation_readiness.is_none()),
        "Motion actions and activation readiness require a Task socket"
    );
    ensure!(
        realtime_turns.is_none() || motion_actions.is_some(),
        "Realtime turns require configured motion actions"
    );
    ensure!(
        realtime_turns.is_none() || listen.ip().is_loopback(),
        "Realtime voice requires a private loopback Console listener"
    );
    ensure!(
        robot_pose_socket.is_none() || model.is_some(),
        "Robot pose socket requires a robot preview manifest"
    );
    let media = match (camera.is_some(), model.is_some()) {
        (true, true) => Some(Lane::CameraAndModel),
        (true, false) => Some(Lane::Camera),
        (false, true) => Some(Lane::Model),
        (false, false) => None,
    };
    let roles = media
        .into_iter()
        .chain(tactile_previews.keys().map(|_| Lane::Camera))
        .chain(tactile_states.keys().map(|_| Lane::Tactile))
        .chain(recorder.as_ref().map(|_| Lane::Recorder))
        .collect::<Vec<_>>();
    let lanes = lane_bindings(listen, lane_start_port, roles, public_origin.is_some())?;
    Ok(Configuration {
        listen,
        task_endpoint,
        activation_readiness,
        motion_actions,
        realtime_turns,
        public_origin,
        timeout,
        http_workers,
        lanes,
        control_scopes: scopes,
        idle_timeout,
        observation,
        gimbal_observation,
        head_joints,
        camera,
        tactile_previews,
        tactile_states,
        touch_displays,
        model,
        robot_pose_socket,
        recorder,
    })
}

fn lane_bindings(
    listen: SocketAddr,
    first: Option<u16>,
    roles: Vec<Lane>,
    public: bool,
) -> Result<Vec<Binding>> {
    let count = roles.len();
    ensure!(
        !public || listen.port() != 0,
        "Set a fixed private Console port for HTTPS"
    );
    if let Some(first) = first {
        let end = usize::from(first) + count;
        ensure!(
            first != 0 && count != 0 && end <= usize::from(u16::MAX) + 1,
            "HTTP lane port range must fit the configured lanes"
        );
        ensure!(
            !(usize::from(first)..end).contains(&usize::from(listen.port())),
            "HTTP lane port range overlaps the console port"
        );
    } else {
        ensure!(
            count == 0 || (listen.ip().is_loopback() && !public),
            "Set --http-lane-start-port for the configured board or HTTPS lanes"
        );
    }
    Ok(roles
        .into_iter()
        .enumerate()
        .map(|(offset, lane)| {
            let port = first.map_or(0, |first| first + offset as u16);
            Binding {
                address: SocketAddr::new(listen.ip(), port),
                lane,
                public,
            }
        })
        .collect())
}

fn valid_https_origin(origin: &str) -> bool {
    let Some(authority) = origin.strip_prefix("https://") else {
        return false;
    };
    let port = if let Some(address) = authority.strip_prefix('[') {
        let Some((host, rest)) = address.split_once(']') else {
            return false;
        };
        let Ok(ip) = host.parse::<Ipv6Addr>() else {
            return false;
        };
        // URL serialization uses hex for the tail of an IPv4-mapped IPv6 address.
        let canonical = match ip.segments() {
            [0, 0, 0, 0, 0, 0xffff, high, low] => format!("::ffff:{high:x}:{low:x}"),
            _ => ip.to_string(),
        };
        if host != canonical {
            return false;
        }
        if rest.is_empty() {
            return true;
        }
        rest.strip_prefix(':').unwrap_or_default()
    } else {
        let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
        let domain = host.strip_suffix('.').unwrap_or(host);
        let last = domain.rsplit('.').next().unwrap_or_default();
        let numeric = last.bytes().all(|byte| byte.is_ascii_digit())
            || last
                .strip_prefix("0x")
                .is_some_and(|suffix| suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
        // Browsers interpret numeric host endings as IPv4, even in non-dotted forms.
        let valid_host = if numeric {
            host.parse::<Ipv4Addr>()
                .is_ok_and(|ip| ip.to_string() == host)
        } else {
            domain.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                    })
            })
        };
        if !valid_host {
            return false;
        }
        if host == authority {
            return true;
        }
        port
    };
    port.parse::<u16>()
        .is_ok_and(|number| number != 0 && number != 443 && number.to_string() == port)
}

pub(super) const USAGE: &str = "Usage: onboard-console <http-address> [<runtime-socket>] <io-timeout-ms> --http-workers <count> [--http-lane-start-port <port>] [--control-idle-ms <ms>] [--control-scope <name> <socket> <binding> <mode> ...] [--observation-socket <absolute-path> [--observation-local-max-age-ms <ms>]] [--gimbal-observation-socket <absolute-path> [<binding>]] [--head-joints <yaw-joint> <pitch-joint> <roll-joint>] [--camera-preview <socket> <stream> <sensor> <max-frame-bytes>] [--tactile-preview <left|right> <socket> <stream> <max-frame-bytes>]... [--tactile-state <pressure|touch> <socket> <stream> <i2c-bus> <i2c-address>]... [--tactile-electrode <stream> <index> <point>]... [--robot-preview <absolute-model-manifest> [--robot-pose-socket <absolute-socket>]] [--recorder-control <absolute-socket>] [--motion-actions <absolute-profile> [--realtime-turns <absolute-relay-socket> <relay-uid> <absolute-state-directory> <retained-turns> <retention-ms>]] [--public-origin <https-origin>] [--activation-readiness <absolute-socket>]";

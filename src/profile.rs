// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::value::{RawValue, to_raw_value};

use crate::contract::{
    ATTITUDE, BoardApplication, ConfigEntry, FLEET_CONTROL, GIMBAL_CONTROL, MediaProvider, Package,
    Release, valid_launch_id,
};

const PROFILE_SCHEMA: u32 = 7;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    schema_version: u32,
    #[serde(
        default,
        deserialize_with = "settings",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    values: BTreeMap<String, ValueSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    policy_services: Option<PolicyServices>,
    #[serde(skip_serializing_if = "Option::is_none")]
    motion_scene: Option<String>,
    inputs: Vec<Input>,
    #[serde(
        default,
        deserialize_with = "settings",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    media: BTreeMap<String, MediaInput>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ServiceManager {
    System,
    User,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PolicyServices {
    pub manager: ServiceManager,
    #[serde(deserialize_with = "settings")]
    pub units: BTreeMap<String, String>,
}

impl PolicyServices {
    fn validate(
        &self,
        package: &Package,
        providers: &BTreeMap<String, ProviderLaunch>,
    ) -> Result<()> {
        ensure!(
            self.units.contains_key(FLEET_CONTROL)
                && self.units.keys().all(|id| providers.contains_key(id))
                && package.artifacts.iter().all(|artifact| {
                    !artifact.is_policy_service()
                        || !providers.contains_key(&artifact.id)
                        || self.units.contains_key(&artifact.id)
                }),
            "policy services must bind the configured Fleet Control and each Skill Runtime, plus the installed body attitude provider, and may only bind configured provider instances"
        );
        let mut declared = BTreeSet::new();
        for unit in self.units.values() {
            ensure!(
                unit.ends_with(".service")
                    && unit.as_bytes()[0].is_ascii_alphanumeric()
                    && unit
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._@-".contains(&c)),
                "invalid systemd service unit {unit:?}"
            );
            ensure!(
                declared.insert(unit),
                "duplicate systemd service unit {unit:?}"
            );
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Input {
    artifact: String,
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    arguments: Vec<Argument>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    config: Option<ProviderConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bmi088_iio: Option<Bmi088Iio>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Bmi088Iio {
    accel_scale: String,
    gyro_scale: String,
    trigger_hz: String,
}

impl Bmi088Iio {
    fn preparation_arguments(self, arguments: &[ProviderArgument]) -> Result<Vec<String>> {
        let mut options = BTreeMap::new();
        let mut pairs = arguments.chunks_exact(2);
        for pair in &mut pairs {
            let [
                ProviderArgument::Literal(option),
                ProviderArgument::Literal(value),
            ] = pair
            else {
                anyhow::bail!("BMI088 provider options must be literal pairs");
            };
            ensure!(
                options.insert(option.as_str(), value.as_str()).is_none(),
                "duplicate BMI088 provider option {option:?}"
            );
        }
        ensure!(
            pairs.remainder().is_empty(),
            "missing BMI088 provider option value"
        );
        let selected = |name: &str| {
            options
                .get(name)
                .copied()
                .with_context(|| format!("missing BMI088 provider option {name}"))
        };
        let mut preparation = Vec::new();
        for (lane, scale) in [("accel", self.accel_scale), ("gyro", self.gyro_scale)] {
            let directory = selected(&format!("--{lane}-iio-directory"))?;
            let bus = selected(&format!("--{lane}-i2c-bus"))?;
            let address = selected(&format!("--{lane}-i2c-address"))?;
            let frequency = selected(&format!("--{lane}-sampling-hz"))?;
            ensure!(
                Path::new(directory).is_absolute()
                    && bus
                        .parse::<u32>()
                        .is_ok_and(|value| value.to_string() == bus)
                    && address
                        .parse::<u8>()
                        .is_ok_and(|value| value <= 127 && value.to_string() == address),
                "BMI088 {lane} requires an absolute IIO path and decimal I2C identity"
            );
            let invalid_decimal =
                || format!("BMI088 {lane} scale and sampling frequency must be positive decimals");
            let scale = canonical_positive_decimal(&scale).with_context(invalid_decimal)?;
            let frequency = canonical_positive_decimal(frequency).with_context(invalid_decimal)?;
            preparation.extend([
                format!("--{lane}"),
                directory.to_owned(),
                bus.to_owned(),
                address.to_owned(),
                scale,
                frequency,
            ]);
        }
        let trigger_hz = canonical_positive_decimal(&self.trigger_hz)
            .context("BMI088 trigger frequency must be a positive decimal")?;
        preparation.extend(["--trigger-hz".to_owned(), trigger_hz]);
        Ok(preparation)
    }
}

fn canonical_positive_decimal(value: &str) -> Option<String> {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let (whole, fraction) = match value.split_once('.') {
        Some((whole, fraction)) if digits(fraction) => (whole, fraction.trim_end_matches('0')),
        Some(_) => return None,
        None => (value, ""),
    };
    if !digits(whole)
        || !value
            .parse::<f64>()
            .is_ok_and(|number| number.is_finite() && number > 0.0)
    {
        return None;
    }
    let whole = whole.trim_start_matches('0');
    let whole = if whole.is_empty() { "0" } else { whole };
    Some(if fraction.is_empty() {
        whole.to_owned()
    } else {
        format!("{whole}.{fraction}")
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MediaInput {
    artifact: String,
    arguments: Vec<TextArgument>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum TextArgument {
    Literal(String),
    Value { value: String },
}

impl TextArgument {
    fn resolve(self, id: &str, values: &mut BTreeMap<String, ResolvedValue>) -> Result<String> {
        let value = match self {
            Self::Literal(value) => value,
            Self::Value { value } => match value_at(values, &value)? {
                Scalar::Text(value) => value.clone(),
                Scalar::Unsigned(value) => value.to_string(),
            },
        };
        ensure!(
            !value.contains('\0'),
            "launch arguments for {id:?} contain a null byte"
        );
        Ok(value)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProviderConfig {
    #[serde(deserialize_with = "settings")]
    settings: BTreeMap<String, Box<RawValue>>,
    assets: Vec<Asset>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    values: Vec<ValueField>,
}

pub(crate) enum ProviderLaunch {
    Arguments {
        arguments: Vec<ProviderArgument>,
        service_uid: Option<u32>,
        iio_preparation: Option<Vec<String>>,
    },
    File {
        entry: Option<PathBuf>,
        config: Vec<u8>,
        service_uid: Option<u32>,
    },
    Media(MediaLaunch),
}

pub(crate) struct MediaLaunch {
    pub(crate) path: PathBuf,
    pub(crate) kind: MediaProvider,
    pub(crate) arguments: Vec<String>,
}

impl ProviderLaunch {
    pub fn config(&self) -> Option<&[u8]> {
        match self {
            Self::Arguments { .. } | Self::Media(_) => None,
            Self::File { config, .. } => Some(config),
        }
    }

    pub(crate) fn service_uid(&self) -> Option<u32> {
        match self {
            Self::Arguments { service_uid, .. } | Self::File { service_uid, .. } => *service_uid,
            Self::Media(_) => None,
        }
    }

    pub(crate) fn iio_preparation(&self) -> Option<&[String]> {
        match self {
            Self::Arguments {
                iio_preparation, ..
            } => iio_preparation.as_deref(),
            Self::File { .. } | Self::Media(_) => None,
        }
    }
}

pub enum ProviderArgument {
    Literal(String),
    Payload(PathBuf),
}

impl ProviderArgument {
    pub fn value(&self, payload: &Path) -> OsString {
        match self {
            Self::Literal(value) => OsString::from(value),
            Self::Payload(path) => payload.join(path).into_os_string(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum Argument {
    Text(TextArgument),
    Artifact { artifact: String },
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
enum Scalar {
    Text(String),
    Unsigned(u64),
}

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
enum ValueSource {
    Scalar(Scalar),
    AssetDigest { sha256_of: AssetBinding },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AssetBinding {
    provider: String,
    field: Vec<Segment>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ValueField {
    field: Vec<Segment>,
    value: String,
}

struct ResolvedValue {
    scalar: Scalar,
    used: bool,
}

fn settings<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, T>, D::Error> {
    struct Settings<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Settings<T> {
        type Value = BTreeMap<String, T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an object of provider settings")
        }

        fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut fields = BTreeMap::new();
            while let Some((name, value)) = map.next_entry::<String, T>()? {
                if fields.insert(name.clone(), value).is_some() {
                    return Err(de::Error::custom(format!(
                        "duplicate provider setting {name:?}"
                    )));
                }
            }
            Ok(fields)
        }
    }

    deserializer.deserialize_map(Settings(std::marker::PhantomData))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    field: Vec<Segment>,
    artifact: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub(crate) enum Segment {
    Field(String),
    Index(usize),
}

impl Profile {
    pub(crate) fn motion_scene_sha256(&self, package: &Package) -> Result<Option<String>> {
        self.motion_scene
            .as_deref()
            .map(|id| {
                let asset = package
                    .artifact(id)
                    .context("missing approved motion scene")?;
                ensure!(
                    !asset.executable && asset.config_version.is_none(),
                    "motion scene must select an approved non-executable asset"
                );
                Ok(asset.build.sha256.clone())
            })
            .transpose()
    }

    fn config(&self, provider: &str) -> Option<&ProviderConfig> {
        self.inputs
            .iter()
            .find(|input| input.artifact == provider)
            .and_then(|input| input.config.as_ref())
    }

    /// Change references at already approved asset paths.
    pub(crate) fn replace_asset_paths<const N: usize>(
        &mut self,
        provider: &str,
        fields: [&[Segment]; N],
        replacement: [&str; N],
    ) -> Result<[String; N]> {
        let config = self
            .inputs
            .iter_mut()
            .find(|input| input.artifact == provider)
            .and_then(|input| input.config.as_mut())
            .with_context(|| format!("missing approved file configuration for {provider:?}"))?;
        let mut indices = [0; N];
        for (offset, field) in fields.into_iter().enumerate() {
            let index = config
                .assets
                .iter()
                .position(|asset| asset.field == field)
                .context("profile has no approved asset at the selected path")?;
            ensure!(
                !indices[..offset].contains(&index),
                "policy selects the same asset field twice"
            );
            indices[offset] = index;
        }
        Ok(std::array::from_fn(|n| {
            std::mem::replace(
                &mut config.assets[indices[n]].artifact,
                replacement[n].into(),
            )
        }))
    }

    pub(crate) fn provider_inputs(
        self,
        release: &Release,
        payload: &Path,
    ) -> Result<(BTreeMap<String, ProviderLaunch>, Option<PolicyServices>)> {
        ensure!(
            self.schema_version == PROFILE_SCHEMA,
            "unsupported profile schema version {}",
            self.schema_version
        );
        let package = &release.board_runtime;
        let mut values = self.resolve_values(package)?;
        let mut providers = BTreeMap::new();
        for input in self.inputs {
            let artifact = package.artifact(&input.artifact).with_context(|| {
                format!("profile refers to unknown artifact {:?}", input.artifact)
            })?;
            ensure!(
                artifact.media_provider()?.is_none(),
                "media executable {:?} requires a named media instance",
                artifact.id
            );
            ensure!(
                artifact.config_version.as_deref() == Some(input.version.as_str()),
                "configuration version {:?} for {:?} differs from package contract {:?}",
                input.version,
                artifact.id,
                artifact.config_version
            );
            let application = artifact.board_application();
            ensure!(
                input.bmi088_iio.is_some() == (artifact.id == ATTITUDE),
                "only the body attitude provider requires BMI088 IIO preparation"
            );
            let realtime_relay = matches!(application, Some(BoardApplication::RealtimeRelay));
            ensure!(
                input.service_uid.is_none()
                    || artifact.is_board_control()
                    || artifact.is_skill_provider()
                    || realtime_relay
                    || matches!(
                        application,
                        Some(BoardApplication::Console | BoardApplication::Recorder)
                    ),
                "service_uid is only used by the Skill Runtime, Board Control, Console, Recorder and Realtime relay, not {:?}",
                artifact.id
            );
            ensure!(
                !realtime_relay || input.service_uid.is_some(),
                "Realtime relay requires an approved service_uid"
            );
            let launch = if let Some(entry) = &artifact.config_entry {
                ensure!(
                    input.arguments.is_empty(),
                    "file-configured provider {:?} does not accept profile launch arguments",
                    artifact.id
                );
                let config = input
                    .config
                    .with_context(|| format!("missing file configuration for {:?}", artifact.id))?;
                let config = config.resolve(package, &artifact.id, payload, &mut values)?;
                let entry = match entry {
                    ConfigEntry::Native => None,
                    ConfigEntry::Artifact(id) => Some(
                        package
                            .artifact(id)
                            .context("missing configuration entry artifact")?
                            .path()
                            .to_owned(),
                    ),
                };
                ProviderLaunch::File {
                    entry,
                    config,
                    service_uid: input.service_uid,
                }
            } else {
                ensure!(
                    input.config.is_none(),
                    "command-line provider {:?} does not accept file configuration",
                    artifact.id
                );
                let arguments: Vec<_> = input
                    .arguments
                    .into_iter()
                    .map(|argument| match argument {
                        Argument::Text(text) => text
                            .resolve(&artifact.id, &mut values)
                            .map(ProviderArgument::Literal),
                        Argument::Artifact { artifact: asset } => {
                            let selection = package.artifact(&asset).with_context(|| {
                                format!(
                                    "launch arguments for {:?} refer to unknown artifact {asset:?}",
                                    artifact.id
                                )
                            })?;
                            Ok(ProviderArgument::Payload(selection.path().to_owned()))
                        }
                    })
                    .collect::<Result<_>>()?;
                let iio_preparation = input
                    .bmi088_iio
                    .map(|iio| iio.preparation_arguments(&arguments))
                    .transpose()?;
                ProviderLaunch::Arguments {
                    arguments,
                    service_uid: input.service_uid,
                    iio_preparation,
                }
            };
            ensure!(
                providers.insert(input.artifact, launch).is_none(),
                "multiple configurations for {:?}",
                artifact.id
            );
        }
        for (id, input) in self.media {
            ensure!(valid_launch_id(&id), "invalid media instance ID {id:?}");
            ensure!(
                package.artifact(&id).is_none(),
                "media instance {id:?} conflicts with an artifact ID"
            );
            let artifact = package
                .artifact(&input.artifact)
                .with_context(|| format!("media instance {id:?} refers to an unknown artifact"))?;
            let kind = artifact
                .media_provider()?
                .with_context(|| format!("media instance {id:?} requires a media executable"))?;
            let arguments = input
                .arguments
                .into_iter()
                .map(|argument| argument.resolve(&id, &mut values))
                .collect::<Result<_>>()?;
            providers.insert(
                id,
                ProviderLaunch::Media(MediaLaunch {
                    path: artifact.path().to_owned(),
                    kind,
                    arguments,
                }),
            );
        }
        for artifact in &package.artifacts {
            ensure!(
                artifact.config_version.is_none()
                    || providers.contains_key(&artifact.id)
                    || artifact.id == ATTITUDE
                    || artifact.media_provider()?.is_some(),
                "profile lacks required configuration for {:?}",
                artifact.id
            );
        }
        if let Some((name, _)) = values.iter().find(|(_, value)| !value.used) {
            anyhow::bail!("unused profile value {name:?}");
        }
        bind_attitude(&mut providers, self.policy_services.as_ref())?;
        if let Some(services) = &self.policy_services {
            services.validate(package, &providers)?;
        }
        Ok((providers, self.policy_services))
    }

    fn resolve_values(&self, package: &Package) -> Result<BTreeMap<String, ResolvedValue>> {
        self.values
            .iter()
            .map(|(name, source)| {
                let value = match source {
                    ValueSource::Scalar(value) => value.clone(),
                    ValueSource::AssetDigest { sha256_of } => {
                        let digest = self
                            .asset_digest(package, sha256_of)
                            .with_context(|| format!("resolve profile value {name:?}"))?;
                        Scalar::Text(digest.to_owned())
                    }
                };
                Ok((
                    name.clone(),
                    ResolvedValue {
                        scalar: value,
                        used: false,
                    },
                ))
            })
            .collect()
    }

    fn asset_digest<'a>(&self, package: &'a Package, source: &AssetBinding) -> Result<&'a str> {
        let config = self
            .config(&source.provider)
            .context("missing provider configuration")?;
        let mut matching = config
            .assets
            .iter()
            .filter(|asset| asset.field == source.field);
        let asset = matching.next().context("missing asset binding")?;
        ensure!(matching.next().is_none(), "ambiguous asset binding");
        let approved = package
            .artifact(&asset.artifact)
            .with_context(|| format!("unknown asset {:?}", asset.artifact))?;
        Ok(&approved.build.sha256)
    }
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct AttitudeSource {
    pub socket: String,
    provider_uid: u32,
}

impl AttitudeSource {
    pub fn from_fleet(fleet: &ProviderLaunch) -> Result<Self> {
        Self::configured(fleet)?.context("Fleet has no body attitude source")
    }

    pub fn configured(fleet: &ProviderLaunch) -> Result<Option<Self>> {
        Self::from_config(fleet, "/control/device/policy_setup/attitude")
    }

    pub(crate) fn from_gimbal(gimbal: &ProviderLaunch) -> Result<Option<Self>> {
        Self::from_config(gimbal, "/hardware/body/attitude")
    }

    fn from_config(provider: &ProviderLaunch, field: &str) -> Result<Option<Self>> {
        let Some(bytes) = provider.config() else {
            return Ok(None);
        };
        let config: serde_json::Value = serde_json::from_slice(bytes)?;
        Ok(config.pointer(field).map(Self::deserialize).transpose()?)
    }
}

fn bind_attitude(
    providers: &mut BTreeMap<String, ProviderLaunch>,
    services: Option<&PolicyServices>,
) -> Result<()> {
    let gimbal = providers
        .get(GIMBAL_CONTROL)
        .map(AttitudeSource::from_gimbal)
        .transpose()?
        .flatten();
    if !providers.contains_key(ATTITUDE) {
        ensure!(
            gimbal.is_none(),
            "G474 body input requires the installed attitude provider"
        );
        return Ok(());
    }
    let services = services
        .filter(|services| services.manager == ServiceManager::System)
        .context("the body attitude provider requires system-managed IIO preparation")?;

    let fleet = providers
        .get(FLEET_CONTROL)
        .context("body attitude provider requires Fleet Control")?;
    let source = AttitudeSource::from_fleet(fleet)?;
    let fleet_uid = fleet
        .service_uid()
        .context("body attitude provider requires Fleet service_uid")?;
    ensure!(
        Path::new(&source.socket).is_absolute()
            && source.provider_uid != u32::MAX
            && fleet_uid != u32::MAX,
        "invalid Fleet body attitude socket or peer UID"
    );
    let gimbal_uid = if let Some(gimbal) = gimbal {
        ensure!(
            source == gimbal,
            "G474 and Fleet must select the same attitude socket and provider UID"
        );
        let uid = providers[GIMBAL_CONTROL]
            .service_uid()
            .context("G474 body input requires a G474 service_uid")?;
        ensure!(
            uid != u32::MAX && uid != fleet_uid && services.units.contains_key(GIMBAL_CONTROL),
            "G474 body input requires a distinct reader UID and a managed G474 unit"
        );
        Some(uid)
    } else {
        None
    };
    let Some(ProviderLaunch::Arguments {
        arguments,
        service_uid,
        ..
    }) = providers.get_mut(ATTITUDE)
    else {
        anyhow::bail!("body attitude provider requires argument configuration");
    };
    ensure!(
        arguments.iter().all(|argument| !matches!(
            argument,
            ProviderArgument::Literal(value) if matches!(value.as_str(), "--socket" | "--reader-uid")
        )),
        "body attitude socket and reader UIDs must come from the Control profiles"
    );
    *service_uid = Some(source.provider_uid);
    arguments.extend(["--socket".to_owned(), source.socket].map(ProviderArgument::Literal));
    for uid in std::iter::once(fleet_uid).chain(gimbal_uid) {
        arguments
            .extend(["--reader-uid".to_owned(), uid.to_string()].map(ProviderArgument::Literal));
    }
    Ok(())
}

fn value_at<'a>(values: &'a mut BTreeMap<String, ResolvedValue>, name: &str) -> Result<&'a Scalar> {
    let value = values
        .get_mut(name)
        .with_context(|| format!("unknown profile value {name:?}"))?;
    value.used = true;
    Ok(&value.scalar)
}

impl ProviderConfig {
    fn resolve(
        self,
        package: &Package,
        id: &str,
        payload: &Path,
        values: &mut BTreeMap<String, ResolvedValue>,
    ) -> Result<Vec<u8>> {
        let mut fields = Projection::fields(self.settings);
        for asset in self.assets {
            let selected = package.artifact(&asset.artifact).with_context(|| {
                format!(
                    "configuration for {id:?} refers to unknown asset {:?}",
                    asset.artifact
                )
            })?;
            let path = payload.join(selected.path());
            inject_field(&mut fields, &asset.field, to_raw_value(&path)?)
                .with_context(|| format!("configuration for {id:?} has an invalid asset field"))?;
        }
        for field in self.values {
            let value = to_raw_value(value_at(values, &field.value)?)?;
            inject_field(&mut fields, &field.field, value)
                .with_context(|| format!("configuration for {id:?} has an invalid value field"))?;
        }
        Ok(serde_json::to_vec_pretty(&Projection::finish_fields(
            fields,
        )?)?)
    }
}

// Decode only containers on projection paths. Other provider settings retain
// their exact JSON bytes, including settings nested under a touched container.
enum Projection {
    Raw(Box<RawValue>),
    Object(BTreeMap<String, Self>),
    Array(Vec<Self>),
}

impl Projection {
    fn fields(fields: BTreeMap<String, Box<RawValue>>) -> BTreeMap<String, Self> {
        fields
            .into_iter()
            .map(|(name, raw)| (name, Self::Raw(raw)))
            .collect()
    }

    fn finish_fields(fields: BTreeMap<String, Self>) -> Result<BTreeMap<String, Box<RawValue>>> {
        fields
            .into_iter()
            .map(|(name, value)| Ok((name, value.finish()?)))
            .collect()
    }

    fn finish(self) -> Result<Box<RawValue>> {
        Ok(match self {
            Self::Raw(raw) => raw,
            Self::Object(fields) => to_raw_value(&Self::finish_fields(fields)?)?,
            Self::Array(items) => {
                let items = items
                    .into_iter()
                    .map(Self::finish)
                    .collect::<Result<Vec<_>>>()?;
                to_raw_value(&items)?
            }
        })
    }

    fn inject(&mut self, path: &[Segment], value: Box<RawValue>) -> Result<()> {
        match path {
            [Segment::Index(index), rest @ ..] => {
                if let Self::Raw(raw) = self {
                    let items: Vec<Box<RawValue>> = serde_json::from_str(raw.get())?;
                    *self = Self::Array(items.into_iter().map(Self::Raw).collect());
                }
                let Self::Array(items) = self else {
                    anyhow::bail!("invalid type: map, expected a sequence");
                };
                let element = items
                    .get_mut(*index)
                    .context("asset array index does not exist")?;
                if rest.is_empty() {
                    ensure!(
                        matches!(element, Self::Raw(raw) if raw.get() == "null"),
                        "asset array index has a conflicting value"
                    );
                    *element = Self::Raw(value);
                    Ok(())
                } else {
                    element.inject(rest, value)
                }
            }
            _ => {
                if let Self::Raw(raw) = self {
                    let fields = settings(&mut serde_json::Deserializer::from_str(raw.get()))?;
                    *self = Self::Object(Self::fields(fields));
                }
                let Self::Object(fields) = self else {
                    anyhow::bail!(
                        "invalid type: sequence, expected an object of provider settings"
                    );
                };
                inject_field(fields, path, value)
            }
        }
    }
}

fn inject_field(
    fields: &mut BTreeMap<String, Projection>,
    path: &[Segment],
    value: Box<RawValue>,
) -> Result<()> {
    match path {
        [Segment::Field(name)] => {
            ensure!(
                !name.is_empty() && !fields.contains_key(name),
                "empty or conflicting asset field {name:?}"
            );
            fields.insert(name.clone(), Projection::Raw(value));
            Ok(())
        }
        [Segment::Field(name), rest @ ..] if !name.is_empty() => {
            let child = fields
                .get_mut(name)
                .context("asset parent field does not exist")?;
            child.inject(rest, value)
        }
        _ => anyhow::bail!("asset field path must select an object field"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bmi088_preparation_reuses_the_provider_endpoints_and_sampling_rates() -> Result<()> {
        let iio = || Bmi088Iio {
            accel_scale: "00.00100".into(),
            gyro_scale: "0.002".into(),
            trigger_hz: "0200.00".into(),
        };
        let mut arguments = [
            "--accel-iio-directory",
            "/sys/bus/iio/devices/iio:device2",
            "--accel-i2c-bus",
            "3",
            "--accel-i2c-address",
            "25",
            "--accel-sampling-hz",
            "0100.0",
            "--gyro-iio-directory",
            "/sys/bus/iio/devices/iio:device4",
            "--gyro-i2c-bus",
            "3",
            "--gyro-i2c-address",
            "105",
            "--gyro-sampling-hz",
            "200",
        ]
        .into_iter()
        .map(|value| ProviderArgument::Literal(value.into()))
        .collect::<Vec<_>>();
        assert_eq!(
            iio().preparation_arguments(&arguments)?,
            [
                "--accel",
                "/sys/bus/iio/devices/iio:device2",
                "3",
                "25",
                "0.001",
                "100",
                "--gyro",
                "/sys/bus/iio/devices/iio:device4",
                "3",
                "105",
                "0.002",
                "200",
                "--trigger-hz",
                "200",
            ],
        );
        arguments[15] = ProviderArgument::Literal("2e2".into());
        assert!(
            iio()
                .preparation_arguments(&arguments)
                .unwrap_err()
                .to_string()
                .contains("positive decimals")
        );
        arguments.truncate(14);
        assert!(
            iio()
                .preparation_arguments(&arguments)
                .unwrap_err()
                .to_string()
                .contains("--gyro-sampling-hz")
        );
        Ok(())
    }

    #[test]
    fn attitude_launch_uses_the_projected_fleet_peer_and_reader() -> Result<()> {
        let services = PolicyServices {
            manager: ServiceManager::System,
            units: BTreeMap::new(),
        };
        let settings = serde_json::json!({"control": {"device": {"policy_setup": {
            "attitude": {"socket": "/run/attitude/body.sock", "provider_uid": 101}
        }}}});
        let fleet = ProviderLaunch::File {
            entry: None,
            config: serde_json::to_vec(&settings)?,
            service_uid: Some(202),
        };
        let attitude = ProviderLaunch::Arguments {
            arguments: vec![
                ProviderArgument::Literal("--period-ms".into()),
                ProviderArgument::Literal("15".into()),
            ],
            service_uid: None,
            iio_preparation: None,
        };
        let mut providers =
            BTreeMap::from([(FLEET_CONTROL.into(), fleet), (ATTITUDE.into(), attitude)]);
        bind_attitude(&mut providers, Some(&services))?;
        let ProviderLaunch::Arguments {
            service_uid,
            arguments,
            ..
        } = &providers[ATTITUDE]
        else {
            panic!("expected argument configuration");
        };
        assert_eq!(*service_uid, Some(101));
        let argv: Vec<_> = arguments
            .iter()
            .map(|arg| arg.value(Path::new("payload")))
            .collect();
        assert_eq!(
            argv,
            [
                "--period-ms",
                "15",
                "--socket",
                "/run/attitude/body.sock",
                "--reader-uid",
                "202"
            ]
        );
        providers.insert(
            ATTITUDE.into(),
            ProviderLaunch::Arguments {
                arguments: vec![
                    ProviderArgument::Literal("--reader-uid".into()),
                    ProviderArgument::Literal("303".into()),
                ],
                service_uid: None,
                iio_preparation: None,
            },
        );
        let error = bind_attitude(&mut providers, Some(&services)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("reader UIDs must come from the Control profiles")
        );
        Ok(())
    }

    #[test]
    fn gimbal_body_input_shares_the_fleet_source_with_its_own_reader_uid() -> Result<()> {
        let mut services = PolicyServices {
            manager: ServiceManager::System,
            units: BTreeMap::from([(GIMBAL_CONTROL.into(), "onboard-gimbal.service".into())]),
        };
        let fixture = |gimbal_socket, provider_uid, gimbal_uid| -> Result<_> {
            let fleet = ProviderLaunch::File {
                entry: None,
                config: serde_json::to_vec(&serde_json::json!({
                    "control": {"device": {"policy_setup": {
                        "attitude": {"socket": "/run/attitude/body.sock", "provider_uid": 101}
                    }}}
                }))?,
                service_uid: Some(202),
            };
            let gimbal = ProviderLaunch::File {
                entry: None,
                config: serde_json::to_vec(&serde_json::json!({
                    "hardware": {"body": {"attitude": {
                        "socket": gimbal_socket, "provider_uid": provider_uid
                    }}}
                }))?,
                service_uid: Some(gimbal_uid),
            };
            let attitude = ProviderLaunch::Arguments {
                arguments: Vec::new(),
                service_uid: None,
                iio_preparation: None,
            };
            Ok(BTreeMap::from([
                (FLEET_CONTROL.into(), fleet),
                (GIMBAL_CONTROL.into(), gimbal),
                (ATTITUDE.into(), attitude),
            ]))
        };
        let path = "/run/attitude/body.sock";
        let mut providers = fixture(path, 101, 303)?;
        bind_attitude(&mut providers, Some(&services))?;
        let ProviderLaunch::Arguments { arguments, .. } = &providers[ATTITUDE] else {
            panic!("expected argument configuration");
        };
        let argv: Vec<_> = arguments
            .iter()
            .map(|arg| arg.value(Path::new("payload")))
            .collect();
        assert_eq!(
            argv,
            [
                "--socket",
                path,
                "--reader-uid",
                "202",
                "--reader-uid",
                "303"
            ]
        );
        for (gimbal_socket, provider_uid) in [("/run/other/body.sock", 101), (path, 404)] {
            assert!(
                bind_attitude(
                    &mut fixture(gimbal_socket, provider_uid, 303)?,
                    Some(&services)
                )
                .unwrap_err()
                .to_string()
                .contains("same attitude socket and provider UID")
            );
        }
        assert!(
            bind_attitude(&mut fixture(path, 101, 202)?, Some(&services))
                .unwrap_err()
                .to_string()
                .contains("distinct reader UID")
        );
        let mut providers = fixture(path, 101, 303)?;
        providers.remove(ATTITUDE);
        assert!(
            bind_attitude(&mut providers, Some(&services))
                .unwrap_err()
                .to_string()
                .contains("installed attitude provider")
        );
        services.units.clear();
        assert!(
            bind_attitude(&mut fixture(path, 101, 303)?, Some(&services))
                .unwrap_err()
                .to_string()
                .contains("managed G474 unit")
        );
        Ok(())
    }
}

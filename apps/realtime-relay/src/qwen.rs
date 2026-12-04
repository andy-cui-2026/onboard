// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::{
    collections::BTreeMap,
    future::poll_fn,
    io::ErrorKind,
    num::NonZeroU32,
    pin::Pin,
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{Sink, SinkExt, Stream};
use onboard_realtime_wire::{SelectedSkill, TOOL};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::TcpStream,
    sync::{mpsc, watch},
    time::{Instant, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{
        Error as WebSocketError, Message,
        client::IntoClientRequest,
        http::{HeaderValue, Uri},
        protocol::WebSocketConfig,
    },
};

use crate::{Phase, Progress, timeout_at};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const PCM_INPUT_RATE: u32 = 16_000;
const PCM_OUTPUT_RATE: u32 = 24_000;
const PCM_CHANNELS: u8 = 1;
const PCM_SAMPLE_FORMAT: &str = "s16le";

pub struct Endpoint {
    address: String,
    model: String,
    voice: String,
}

impl Endpoint {
    pub fn new(endpoint: &str, model: &str, voice: &str) -> Result<Self> {
        let uri: Uri = endpoint
            .parse()
            .context("Invalid Realtime provider endpoint")?;
        ensure!(
            uri.scheme_str() == Some("wss")
                && uri
                    .authority()
                    .is_some_and(|authority| !authority.as_str().contains('@'))
                && uri.query().is_none()
                && !endpoint.contains('#')
                && !uri.path().is_empty()
                && !model.is_empty()
                && model
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
                && !voice.trim().is_empty(),
            "Expected a WSS endpoint, model and voice in the approved profile"
        );
        Ok(Self {
            address: format!("{endpoint}?model={model}"),
            model: model.into(),
            voice: voice.into(),
        })
    }
}

pub struct Supplier {
    endpoint: Endpoint,
    credential: HeaderValue,
    io: Duration,
}

impl Supplier {
    pub fn new(endpoint: Endpoint, key: &str, io: Duration) -> Result<Self> {
        let mut credential = HeaderValue::from_str(&format!("Bearer {key}"))?;
        credential.set_sensitive(true);
        Ok(Self {
            endpoint,
            credential,
            io,
        })
    }

    async fn connect(&self) -> Result<Socket> {
        let mut request = self
            .endpoint
            .address
            .as_str()
            .into_client_request()
            .map_err(|_| anyhow::anyhow!("Realtime provider upgrade request is invalid"))?;
        request
            .headers_mut()
            .insert("Authorization", self.credential.clone());
        let config = WebSocketConfig::default()
            .write_buffer_size(0)
            .max_frame_size(Some(64 * 1024))
            .max_message_size(Some(64 * 1024))
            .max_write_buffer_size(onboard_realtime_wire::IMAGE_FRAME_LIMIT);
        timeout(self.io, async {
            let host = request
                .uri()
                .host()
                .context("Realtime provider upgrade request has no host")?
                .trim_start_matches('[')
                .trim_end_matches(']');
            let port = request.uri().port_u16().unwrap_or(443);
            let stream = TcpStream::connect((host, port)).await.map_err(|error| {
                let kind = error.kind();
                anyhow::anyhow!("Realtime provider DNS or TCP connection failed ({kind:?})")
            })?;
            stream.set_nodelay(true).map_err(|error| {
                let kind = error.kind();
                anyhow::anyhow!("Realtime provider TCP configuration failed ({kind:?})")
            })?;
            let (socket, _) = client_async_tls_with_config(request, stream, Some(config), None)
                .await
                .map_err(upgrade_error)?;
            Ok(socket)
        })
        .await
        .map_err(|_| anyhow::anyhow!("Realtime provider connection deadline elapsed"))?
    }
}

fn upgrade_error(error: WebSocketError) -> anyhow::Error {
    // Log only the failure class and safe numeric or enum metadata.
    match error {
        WebSocketError::Http(response) => anyhow::anyhow!(
            "Realtime provider HTTP upgrade rejected ({})",
            response.status().as_u16()
        ),
        WebSocketError::Tls(_) => anyhow::anyhow!("Realtime provider TLS handshake failed"),
        WebSocketError::Io(error) if error.kind() == ErrorKind::InvalidData => {
            anyhow::anyhow!("Realtime provider TLS handshake failed (InvalidData)")
        }
        WebSocketError::Io(error) => anyhow::anyhow!(
            "Realtime provider TLS or upgrade transport failed ({:?})",
            error.kind()
        ),
        _ => anyhow::anyhow!("Realtime provider WebSocket upgrade protocol failed"),
    }
}

pub fn validate_audio(pcm: &str) -> Result<()> {
    ensure!(
        pcm.len() <= 12_288,
        "Realtime audio chunk exceeds its limit"
    );
    let raw = STANDARD.decode(pcm)?;
    ensure!(
        !raw.is_empty() && raw.len().is_multiple_of(2),
        "Invalid PCM16 audio chunk"
    );
    Ok(())
}

#[derive(Default)]
pub struct ImageUpdate {
    sequence: Option<NonZeroU32>,
    frame: Option<VideoFrame>,
}

impl ImageUpdate {
    pub fn replace(&mut self, sequence: NonZeroU32, frame: Option<VideoFrame>) -> bool {
        if self.sequence.is_some_and(|current| sequence <= current) {
            return false;
        }
        self.sequence = Some(sequence);
        self.frame = frame;
        true
    }
}

pub struct VideoFrame {
    jpeg: String,
    received: Instant,
}

const IMAGE_INTERVAL: Duration = Duration::from_secs(1);
const IMAGE_EVENT_PREFIX: &str = "event_console_image_";

impl VideoFrame {
    pub fn new(jpeg: String) -> Result<Self> {
        ensure!(
            jpeg.len() <= onboard_realtime_wire::IMAGE_LIMIT,
            "Realtime image exceeds its limit"
        );
        let bytes = STANDARD
            .decode(&jpeg)
            .map_err(|_| anyhow::anyhow!("Invalid Realtime image encoding"))?;
        ensure!(
            bytes.starts_with(&[0xff, 0xd8, 0xff]) && bytes.ends_with(&[0xff, 0xd9]),
            "Realtime image must be JPEG"
        );
        Ok(Self {
            jpeg,
            received: Instant::now(),
        })
    }
}

async fn send(socket: &mut Socket, message: Value, io: Duration) -> Result<()> {
    timeout(io, socket.send(Message::Text(message.to_string().into()))).await??;
    Ok(())
}

async fn try_send_image(
    socket: &mut Socket,
    images: &mut watch::Receiver<ImageUpdate>,
) -> Result<Option<NonZeroU32>> {
    poll_fn(|cx| {
        let mut socket = Pin::new(&mut *socket);
        match socket.as_mut().poll_flush(cx) {
            Poll::Pending => return Poll::Ready(Ok(None)),
            Poll::Ready(result) => result?,
        }
        match socket.get_ref().get_ref().poll_write_ready(cx) {
            Poll::Pending => return Poll::Ready(Ok(None)),
            Poll::Ready(result) => result?,
        }
        // Keep the latest update locked until the transport accepts it. A clear
        // accepted before this point removes the frame, even after notification.
        let image = images.borrow_and_update();
        let (Some(sequence), Some(frame)) = (image.sequence, &image.frame) else {
            return Poll::Ready(Ok(None));
        };
        if frame.received.elapsed() >= IMAGE_INTERVAL {
            return Poll::Ready(Ok(None));
        }
        let event_id = format!("{IMAGE_EVENT_PREFIX}{sequence}");
        let event =
            json!({"type": "input_image_buffer.append", "event_id": event_id, "image": frame.jpeg});
        Poll::Ready(
            match socket.start_send(Message::Text(event.to_string().into())) {
                Ok(()) => Ok(Some(sequence)),
                Err(WebSocketError::WriteBufferFull(_)) => Ok(None),
                Err(error) => Err(error.into()),
            },
        )
    })
    .await
}

async fn event(socket: &mut Socket, image_flushing: &mut bool) -> Result<Value> {
    while let Some(message) = poll_fn(|cx| {
        let mut socket = Pin::new(&mut *socket);
        if *image_flushing && let Poll::Ready(result) = socket.as_mut().poll_flush(cx) {
            result?;
            *image_flushing = false;
        }
        socket.poll_next(cx)
    })
    .await
    {
        match message? {
            Message::Text(text) => return Ok(serde_json::from_str(&text)?),
            Message::Close(_) => break,
            _ => {}
        }
    }
    anyhow::bail!("Realtime provider closed the response")
}

fn field<'a>(event: &'a Value, name: &str) -> Result<&'a str> {
    event[name]
        .as_str()
        .filter(|value| !value.is_empty())
        .context("Missing Realtime event field")
}

#[derive(Deserialize)]
struct FinalResponse {
    id: String,
    conversation_id: String,
    status: String,
    output: Vec<FinalItem>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FinalItem {
    Message,
    FunctionCall {
        id: String,
        status: String,
        name: String,
        call_id: String,
        arguments: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    skill_id: String,
}

fn provider_id(value: &str) -> Result<&str> {
    // The five retained identities must fit the Unix frame even when JSON-escaped.
    const MAX_PROVIDER_ID_BYTES: usize = 256;
    ensure!(
        (1..=MAX_PROVIDER_ID_BYTES).contains(&value.len()),
        "Invalid Realtime provider identity"
    );
    Ok(value)
}

fn final_selection(
    event: &Value,
    session: &str,
    conversation: &str,
    response: &str,
    skills: &BTreeMap<String, String>,
) -> Result<Option<SelectedSkill>> {
    let response_object = &event["response"];
    let final_response = FinalResponse::deserialize(response_object)?;
    ensure!(
        final_response.id == response && final_response.conversation_id == conversation,
        "Realtime response identity changed"
    );
    verify_output_format(response_object)?;
    if final_response.status == "cancelled" {
        return Ok(None);
    }
    ensure!(
        final_response.status == "completed",
        "Realtime response did not complete"
    );
    let mut calls = final_response
        .output
        .into_iter()
        .filter(|item| !matches!(item, FinalItem::Message));
    let Some(item) = calls.next() else {
        return Ok(None);
    };
    let FinalItem::FunctionCall {
        id,
        status,
        name,
        call_id,
        arguments,
    } = item
    else {
        anyhow::bail!("Invalid Realtime tool result");
    };
    ensure!(
        calls.next().is_none() && status == "completed" && name == TOOL,
        "Invalid Realtime tool result"
    );
    let choice: Choice = serde_json::from_str(&arguments)?;
    ensure!(
        skills.contains_key(&choice.skill_id),
        "Realtime tool selected an unavailable skill"
    );
    provider_id(&id)?;
    provider_id(&call_id)?;
    Ok(Some(SelectedSkill {
        session_id: session.into(),
        conversation_id: conversation.into(),
        response_id: response.into(),
        item_id: id,
        call_id,
        skill_id: choice.skill_id,
    }))
}

const MAX_SPOKEN_COMMAND_BYTES: usize = 256;

fn words(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn matches_spoken_command(transcript: &str, skill: &str, name: &str) -> bool {
    if transcript.len() > MAX_SPOKEN_COMMAND_BYTES || transcript.contains(['?', '？']) {
        return false;
    }
    let spoken = transcript.trim().trim_end_matches(['.', '!', '。', '！']);
    let english = words(spoken);
    let english = english
        .strip_prefix("please ")
        .or_else(|| english.strip_prefix("please, "))
        .unwrap_or(&english);
    if let Some(command) = ["run ", "start ", "perform "]
        .into_iter()
        .find_map(|verb| english.strip_prefix(verb))
        && (command == words(name) || command.eq_ignore_ascii_case(&skill.replace('_', " ")))
    {
        return true;
    }
    let chinese: String = spoken.split_whitespace().collect();
    let chinese = chinese
        .strip_prefix("请你")
        .or_else(|| chinese.strip_prefix('请'))
        .unwrap_or(&chinese)
        .trim_start_matches(['，', ',']);
    include_str!("spoken-commands.tsv").lines().any(|line| {
        line.split_once('\t')
            .is_some_and(|(id, command)| id == skill && (command == english || command == chinese))
    })
}

fn qualified_selection(
    selection: Option<SelectedSkill>,
    transcript: Option<&str>,
    skills: &BTreeMap<String, String>,
) -> Option<SelectedSkill> {
    let skill = selection?;
    let spoken = transcript?;
    let mut matched = skills
        .iter()
        .filter(|(id, name)| matches_spoken_command(spoken, id, name));
    (matched.next().is_some_and(|(id, _)| id == &skill.skill_id) && matched.next().is_none())
        .then_some(skill)
}

fn confirmed_pcm(format: &Value, rate: u32) -> bool {
    format["type"] == "pcm"
        && format["sample_rate"] == rate
        && format
            .get("channels")
            .is_none_or(|value| value == PCM_CHANNELS)
        && format
            .get("sample_format")
            .is_none_or(|value| value == PCM_SAMPLE_FORMAT)
        && format
            .get("packing")
            .is_none_or(|value| value == "interleaved")
        && format
            .get("channel_layout")
            .is_none_or(|value| value == "mono")
}

fn verify_output_format(object: &Value) -> Result<()> {
    ensure!(
        object
            .get("output_audio_format")
            .is_none_or(|value| value == "pcm"),
        "Realtime output format conflicts with the confirmed PCM session"
    );
    Ok(())
}

fn verify_session(event: &Value, session: &str, endpoint: &Endpoint) -> Result<()> {
    let confirmed = &event["session"];
    let output = &confirmed["audio"]["output"];
    let reported_voice = output.get("voice").or_else(|| confirmed.get("voice"));
    ensure!(
        event["type"] == "session.updated"
            && field(confirmed, "id")? == session
            && confirmed["model"] == endpoint.model
            && confirmed["turn_detection"]["type"] == "server_vad"
            && confirmed_pcm(&confirmed["audio"]["input"]["format"], PCM_INPUT_RATE)
            && confirmed_pcm(&output["format"], PCM_OUTPUT_RATE)
            && confirmed
                .get("input_audio_format")
                .is_none_or(|value| value == "pcm")
            && reported_voice.is_none_or(|voice| voice == &endpoint.voice),
        "Realtime provider did not confirm the PCM session settings"
    );
    verify_output_format(confirmed)
}

pub async fn run(
    supplier: Arc<Supplier>,
    until: Instant,
    skills: BTreeMap<String, String>,
    progress: Arc<Mutex<Progress>>,
    mut input: mpsc::Receiver<String>,
    mut images: watch::Receiver<ImageUpdate>,
    mut cancelled: watch::Receiver<bool>,
) {
    let result = timeout_at(until, async {
        let mut socket = tokio::select! {
            _ = cancelled.changed() => return Ok(()),
            socket = supplier.connect() => match socket {
                Ok(socket) => socket,
                Err(error) => {
                    eprintln!("{error}");
                    return Err(error);
                }
            },
        };
        tokio::select! {
            biased;
            _ = cancelled.changed() => {
                let _ = send(&mut socket, json!({"type": "response.cancel"}), supplier.io).await;
                let _ = timeout(supplier.io, socket.close(None)).await;
                Ok(())
            }
            result = exchange(&mut socket, &supplier, &skills, &progress, &mut input, &mut images) => result,
        }
    })
    .await;
    if result.is_err() {
        eprintln!("Realtime provider turn deadline elapsed");
    }
    let mut progress = progress.lock().expect("Realtime turn progress");
    progress.transcript_pending = false;
    if !matches!(result, Ok(Ok(())))
        && matches!(
            progress.phase,
            Phase::Connecting | Phase::Listening | Phase::Finishing
        )
    {
        progress.phase = Phase::Unavailable;
        progress.audio.clear();
    }
}

async fn exchange(
    socket: &mut Socket,
    supplier: &Supplier,
    skills: &BTreeMap<String, String>,
    progress: &Mutex<Progress>,
    input: &mut mpsc::Receiver<String>,
    images: &mut watch::Receiver<ImageUpdate>,
) -> Result<()> {
    let mut image_flushing = false;
    let created = timeout(supplier.io, event(socket, &mut image_flushing)).await??;
    ensure!(
        created["type"] == "session.created",
        "Expected the Realtime session acknowledgement"
    );
    ensure!(
        created["session"]["model"] == supplier.endpoint.model,
        "Realtime provider returned another model"
    );
    let session = provider_id(field(&created["session"], "id")?)?;
    let choices: Vec<_> = skills.keys().collect();
    let settings = json!({"type": "session.update", "session": {
        "modalities": ["text", "audio"],
        "turn_detection": {"type": "server_vad"},
        "input_audio_transcription": {"model": "qwen3-asr-flash-realtime"},
        "audio": {
            "input": {"format": {"type": "pcm", "sample_rate": PCM_INPUT_RATE, "channels": PCM_CHANNELS, "sample_format": PCM_SAMPLE_FORMAT}},
            "output": {"format": {"type": "pcm", "sample_rate": PCM_OUTPUT_RATE}, "voice": supplier.endpoint.voice}
        },
        "instructions": "The motion tool starts a robot skill. Call it once only for a clear, direct request to perform one configured skill now. If the intent is ambiguous, ask the user to state the requested skill explicitly. Reply without using the tool for questions, hypothetical or quoted actions, and ordinary conversation. Never claim that the robot ran a skill.",
        "tools": [{"type": "function", "function": {"name": TOOL,
            "description": "Select one configured motion skill for the user's explicit command to run it now",
            "parameters": {"type": "object", "properties": {"skill_id": {"type": "string", "enum": choices}},
                "required": ["skill_id"], "additionalProperties": false}}}]
    }});
    send(socket, settings, supplier.io).await?;
    let updated = timeout(supplier.io, event(socket, &mut image_flushing)).await??;
    verify_session(&updated, session, &supplier.endpoint)?;
    {
        let mut state = progress.lock().expect("Realtime turn progress");
        if matches!(state.phase, Phase::Closed) {
            return Ok(());
        }
        state.phase = Phase::Listening;
    }
    let mut has_audio = false;
    let mut last_image: Option<(Instant, NonZeroU32)> = None;
    let mut stopped = None;
    let mut committed = None;
    let mut response = None;
    let mut transcript_until = None;
    let mut transcript = None;
    let mut pending_selection = None;
    loop {
        tokio::select! {
            biased;
            incoming = async {
                if let Some(until) = transcript_until {
                    Ok(timeout_at(until, event(socket, &mut image_flushing)).await.ok().and_then(Result::ok))
                } else {
                    event(socket, &mut image_flushing).await.map(Some)
                }
            } => {
                let Some(incoming) = incoming? else { return Ok(()) };
                let kind = field(&incoming, "type")?;
                match kind {
                    "error" if last_image.is_some() && (
                        matches!(incoming["error"]["param"].as_str(), Some("image" | "input_image_buffer.append.image"))
                        || incoming["error"]["event_id"].as_str()
                            .and_then(|id| id.strip_prefix(IMAGE_EVENT_PREFIX))
                            .and_then(|sequence| sequence.parse::<NonZeroU32>().ok())
                            .is_some_and(|sequence| last_image.is_some_and(|(_, sent)| sequence <= sent))
                    ) => {}
                    "error" if transcript_until.is_some() => return Ok(()),
                    "error" => anyhow::bail!("Realtime provider rejected the turn"),
                    "session.updated" => verify_session(&incoming, session, &supplier.endpoint)?,
                    "input_audio_buffer.speech_stopped" => {
                        ensure!(has_audio && stopped.is_none() && committed.is_none(), "Unexpected Realtime speech endpoint");
                        stopped = Some(provider_id(field(&incoming, "item_id")?)?.to_owned());
                        let mut state = progress.lock().expect("Realtime turn progress");
                        if matches!(state.phase, Phase::Listening) {
                            state.phase = Phase::Finishing;
                        }
                    }
                    "input_audio_buffer.committed" => {
                        let item = provider_id(field(&incoming, "item_id")?)?;
                        ensure!(stopped.as_deref() == Some(item) && committed.is_none(), "Unexpected Realtime audio commit");
                        committed = Some(item.to_owned());
                        let mut state = progress.lock().expect("Realtime turn progress");
                        state.transcript_pending = true;
                    }
                    "conversation.item.input_audio_transcription.completed" | "conversation.item.input_audio_transcription.failed"
                        if committed.as_deref().is_some_and(|item| incoming["item_id"] == item)
                        && incoming["content_index"] == 0 =>
                    {
                        let mut state = progress.lock().expect("Realtime turn progress");
                        if state.transcript_pending {
                            let input_text = incoming["transcript"].as_str();
                            state.input_transcript = bounded_text(input_text);
                            if kind == "conversation.item.input_audio_transcription.completed" {
                                transcript = input_text.filter(|text| text.len() <= MAX_SPOKEN_COMMAND_BYTES).map(str::to_owned);
                            }
                            state.transcript_pending = false;
                        }
                        if transcript_until.is_some() {
                            if matches!(state.phase, Phase::Complete(None)) {
                                state.phase = Phase::Complete(qualified_selection(pending_selection, transcript.as_deref(), skills));
                            }
                            return Ok(());
                        }
                    }
                    "response.created" => {
                        ensure!(committed.is_some() && response.is_none(), "Unexpected Realtime response");
                        let observed = &incoming["response"];
                        verify_output_format(observed)?;
                        response = Some((
                            provider_id(field(observed, "id")?)?.to_owned(),
                            provider_id(field(observed, "conversation_id")?)?.to_owned(),
                        ));
                    }
                    "response.audio.delta" => {
                        if matches_response(&incoming, &response) {
                            let raw = STANDARD.decode(field(&incoming, "delta")?)?;
                            let mut state = progress.lock().expect("Realtime turn progress");
                            if matches!(state.phase, Phase::Finishing) {
                                state.append_playback(raw)?;
                            }
                        }
                    }
                    "response.audio_transcript.done" | "response.text.done"
                        if matches_response(&incoming, &response) =>
                    {
                        let field = if kind == "response.text.done" { "text" } else { "transcript" };
                        let mut state = progress.lock().expect("Realtime turn progress");
                        if matches!(state.phase, Phase::Finishing)
                            && let Some(text) = bounded_text(incoming[field].as_str()) {
                            state.assistant_text = Some(text);
                        }
                    }
                    "response.done" if transcript_until.is_some() => {}
                    "response.done" => {
                        let (response_id, conversation_id) = response.as_ref().context("Realtime response was not acknowledged")?;
                        let selection = final_selection(&incoming, session, conversation_id, response_id, skills)?;
                        let mut state = progress.lock().expect("Realtime turn progress");
                        if !matches!(state.phase, Phase::Finishing) {
                            return Ok(());
                        }
                        if state.assistant_text.is_none() && incoming["response"]["status"] == "completed" {
                            state.assistant_text = response_text(&incoming["response"]);
                        }
                        if !state.transcript_pending {
                            state.phase = Phase::Complete(qualified_selection(selection, transcript.as_deref(), skills));
                            return Ok(());
                        }
                        state.phase = Phase::Complete(None);
                        pending_selection = selection;
                        transcript_until = Some(Instant::now() + supplier.io);
                    }
                    _ => {}
                }
            }
            pcm = input.recv(), if stopped.is_none() => {
                let Some(pcm) = pcm else { return Ok(()) };
                send(socket, json!({"type": "input_audio_buffer.append", "audio": pcm}), supplier.io).await?;
                has_audio = true;
                image_flushing = false;
            }
            Ok(()) = images.changed(), if stopped.is_none() && has_audio => {
                if input.is_empty()
                    && last_image.is_none_or(|(sent, _)| sent.elapsed() >= IMAGE_INTERVAL)
                    && let Some(sequence) = try_send_image(socket, images).await? {
                    last_image = Some((Instant::now(), sequence));
                    image_flushing = true;
                }
            }
        }
    }
}

fn matches_response(event: &Value, response: &Option<(String, String)>) -> bool {
    response
        .as_ref()
        .is_some_and(|(id, _)| event["response_id"] == id.as_str())
}

fn bounded_text(value: Option<&str>) -> Option<String> {
    let mut text = String::new();
    for character in value?
        .trim()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
    {
        if text.len() + character.len_utf8() > 2048 {
            break;
        }
        text.push(character);
    }
    (!text.is_empty()).then_some(text)
}

fn response_text(response: &Value) -> Option<String> {
    response["output"]
        .as_array()?
        .iter()
        .filter(|item| {
            item["type"] == "message" && item.get("role").is_none_or(|role| role == "assistant")
        })
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .find_map(|part| match part["type"].as_str()? {
            "text" | "output_text" => bounded_text(part["text"].as_str()),
            "audio" | "output_audio" => bounded_text(part["transcript"].as_str()),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_the_camera_discards_pending_images_and_rejects_late_uploads() {
        let frame = || Some(VideoFrame::new(STANDARD.encode([0xff, 0xd8, 0xff, 0xd9])).unwrap());
        let sequence = |value| NonZeroU32::new(value).unwrap();
        let mut pending = ImageUpdate::default();
        assert!(pending.replace(sequence(1), frame()));
        assert!(pending.replace(sequence(3), None));
        assert!(!pending.replace(sequence(2), frame()));
        assert!(!pending.replace(sequence(3), frame()));
        assert!(pending.frame.is_none());
        assert!(pending.replace(sequence(4), frame()));
        assert!(pending.frame.is_some());
    }

    #[test]
    fn selects_only_one_installed_skill_from_the_current_final_response() {
        let skills = BTreeMap::from([("bipedal_walk".into(), "Bipedal Walk".into())]);
        let tool = json!({
            "type": "function_call", "id": "item", "status": "completed", "name": TOOL,
            "call_id": "call", "arguments": r#"{"skill_id":"bipedal_walk"}"#
        });
        let mut final_event = json!({"response": {
            "id": "response", "conversation_id": "conversation", "status": "completed",
            "output": [{"type": "message"}]
        }});
        let select =
            |event: &Value| final_selection(event, "session", "conversation", "response", &skills);
        assert!(select(&final_event).unwrap().is_none());
        final_event["response"]["output"] = json!([tool.clone()]);
        let selection = select(&final_event).unwrap().unwrap();
        assert_eq!(selection.skill_id, "bipedal_walk");
        assert_eq!(selection.response_id, "response");
        assert!(qualified_selection(Some(selection.clone()), None, &skills).is_none());
        assert!(
            qualified_selection(
                Some(selection.clone()),
                Some("双足向前走是什么意思？"),
                &skills
            )
            .is_none()
        );
        assert!(
            qualified_selection(Some(selection.clone()), Some("四足向前走"), &skills).is_none()
        );
        assert!(
            qualified_selection(Some(selection.clone()), Some("双足向前走"), &skills).is_some()
        );
        let mut ambiguous = skills.clone();
        ambiguous.insert("other-skill".into(), "Bipedal Walk".into());
        assert!(
            qualified_selection(Some(selection), Some("Start Bipedal Walk"), &ambiguous).is_none()
        );
        final_event["response"]["id"] = json!("older-response");
        assert!(select(&final_event).is_err());
        final_event["response"]["id"] = json!("response");
        final_event["response"]["output"] = json!([tool.clone(), tool]);
        assert!(select(&final_event).is_err());
    }

    #[test]
    fn matches_direct_bilingual_commands_and_excludes_questions_and_quotations() {
        assert!(matches_spoken_command(
            "Start Balance Check.",
            "custom_skill",
            "Balance Check"
        ));
        for (transcript, skill) in [
            ("Please start Bipedal Walk.", "bipedal_walk"),
            ("Walk forward on two legs.", "bipedal_walk"),
            ("请双足向前走。", "bipedal_walk"),
            ("请用双足向前走。", "bipedal_walk"),
            ("四足向前走。", "quadrupedal_walk"),
            ("切换到四足。", "bipedal_to_quadrupedal"),
            ("Switch to two legs!", "quadrupedal_to_bipedal"),
        ] {
            assert!(
                matches_spoken_command(transcript, skill, ""),
                "{transcript}"
            );
        }
        for transcript in [
            "Can you start Bipedal Walk?",
            "Start Bipedal Walk?",
            "Start Bipedal Walk. Stop.",
            "I said, start bipedal walk.",
            "双足向前走是什么意思？",
            "四足向前走。",
        ] {
            assert!(
                !matches_spoken_command(transcript, "bipedal_walk", ""),
                "{transcript}"
            );
        }
    }

    #[test]
    fn requires_confirmed_pcm_and_rejects_conflicting_audio_fields() {
        let endpoint = Endpoint::new("wss://fixture.invalid/realtime", "fixture", "fixture")
            .expect("fixture endpoint");
        let confirmed = json!({
            "type": "session.updated",
            "session": {
                "id": "session", "model": "fixture", "turn_detection": {"type": "server_vad"},
                "input_audio_format": "pcm", "output_audio_format": "pcm",
                "audio": {
                    "input": {"format": {"type": "pcm", "sample_rate": 16000}},
                    "output": {"format": {"type": "pcm", "sample_rate": 24000}, "voice": "fixture"}
                }
            }
        });
        verify_session(&confirmed, "session", &endpoint).expect("confirmed PCM");
        let mut omitted = confirmed.clone();
        omitted["session"]
            .as_object_mut()
            .expect("fixture session")
            .remove("turn_detection");
        assert!(verify_session(&omitted, "session", &endpoint).is_err());
        for (field, value) in [
            ("/session/turn_detection", Value::Null),
            ("/session/audio", Value::Null),
            ("/session/audio/input/format/sample_rate", json!(8000)),
            ("/session/audio/output/format/type", json!("wav")),
            ("/session/audio/output/format/sample_rate", json!(16000)),
            ("/session/output_audio_format", json!("wav")),
        ] {
            let mut invalid = confirmed.clone();
            *invalid.pointer_mut(field).expect("fixture field") = value;
            assert!(
                verify_session(&invalid, "session", &endpoint).is_err(),
                "{field}"
            );
        }
        let mut invalid = confirmed;
        invalid["session"]["audio"]["output"]["format"]["channels"] = json!(2);
        assert!(verify_session(&invalid, "session", &endpoint).is_err());
    }
}

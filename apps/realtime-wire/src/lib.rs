// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::{collections::BTreeMap, num::NonZeroU32};

use serde::{Deserialize, Serialize};

pub const VERSION: &str = include_str!("../protocol-version");
const _: () = assert!(VERSION.len() == 8);
pub const FRAME_LIMIT: usize = 16 * 1024;
pub const IMAGE_LIMIT: usize = 256 * 1024;
pub const IMAGE_FRAME_LIMIT: usize = IMAGE_LIMIT + 1024;
pub const SKILL_NAME_LIMIT: usize = 128;
pub const TOOL: &str = "select_configured_skill";

#[derive(Clone, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Ticket(String);

impl Ticket {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Ticket {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() == 32
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            Ok(Self(value))
        } else {
            Err("Invalid Realtime turn ticket")
        }
    }
}

impl From<Ticket> for String {
    fn from(ticket: Ticket) -> Self {
        ticket.0
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Resolve {
    pub turn: Ticket,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Resolution {
    pub turn: Ticket,
    pub selection: Option<SelectedSkill>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedSkill {
    pub session_id: String,
    pub conversation_id: String,
    pub response_id: String,
    pub item_id: String,
    pub call_id: String,
    pub skill_id: String,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Browser {
    Audio { turn: Ticket, pcm: String },
    Status { turn: Ticket },
    Cancel { turn: Ticket },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Image {
    pub turn: Ticket,
    pub sequence: NonZeroU32,
    pub jpeg: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Open { skills: BTreeMap<String, String> },
    Retired { turn: Ticket },
    Browser { request: Browser },
    Image { request: Image },
}

impl Command {
    pub fn request_limit(&self) -> usize {
        if matches!(
            self,
            Self::Image {
                request: Image { jpeg: Some(_), .. }
            }
        ) {
            IMAGE_FRAME_LIMIT
        } else {
            FRAME_LIMIT
        }
    }
}

//! Mail's params and results: API types and CLI arguments at once.
use super::{Message, Thread};
use crate::api::{Label, label_map};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct MailSendParams {
    /// Who gets it: an agent's terminal (`t7` or a name) or `owner`.
    pub to: String,
    /// The message (at most 16 KiB; longer goes in a file).
    pub text: String,
    /// Join a conversation: a message (`m42`) or thread (`th7`); without it a new thread starts.
    /// A message of yours passed on this way counts as read (its answer is still owed).
    #[arg(long = "in", value_name = "ID")]
    #[serde(rename = "in", default, skip_serializing_if = "Option::is_none")]
    pub within: Option<String>,
    /// Thread labels, key=value (`card=12`).
    #[arg(long = "label", value_name = "K=V")]
    #[serde(with = "label_map", default)]
    #[schemars(with = "BTreeMap<String, String>")]
    pub labels: Vec<Label>,
    /// A new conversation although the owner waits for your answer.
    #[arg(long)]
    #[serde(default)]
    pub new: bool,
    /// Who sends (`HC_TERMINAL_ID` of an agent; anyone else is the owner).
    #[arg(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct MailReplyParams {
    /// The message you answer (`m42`); without it, the one message waiting for your answer.
    #[arg(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The answer.
    #[arg(skip)]
    #[serde(default)]
    pub text: String,
    /// [ID] TEXT, as typed.
    #[arg(value_name = "[ID] TEXT", num_args = 1..=2, required = true)]
    #[serde(skip)]
    pub words: Vec<String>,
    /// Answer again although you already answered it.
    #[arg(long)]
    #[serde(default)]
    pub again: bool,
    #[arg(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct MailReplyResult {
    /// The answer was already sent: this is it, nothing new went out.
    pub duplicate: bool,
    pub message: Message,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct MailAckParams {
    /// Messages read that need no answer (`m42`).
    #[arg(required = true, value_name = "ID")]
    pub ids: Vec<String>,
    #[arg(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct MailMessagesResult {
    pub messages: Vec<Message>,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct MailListParams {
    /// Whose mail (to or from them): `owner`, `t7` or a name. Default: yours.
    #[arg(long)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailbox: Option<String>,
    /// One conversation (`th7`).
    #[arg(long)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    /// One message (`m42`).
    #[arg(long)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Threads with these labels (`card=12`).
    #[arg(long = "label", value_name = "K=V")]
    #[serde(with = "label_map", default)]
    #[schemars(with = "BTreeMap<String, String>")]
    pub labels: Vec<Label>,
    /// Only these states (queued, delivering, delivered, read, answered, bounced).
    #[arg(long, value_delimiter = ',')]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state: Vec<String>,
    /// Every mailbox.
    #[arg(long)]
    #[serde(default)]
    pub all: bool,
    #[arg(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct MailListResult {
    /// Oldest first.
    pub messages: Vec<Message>,
    /// The threads they belong to.
    pub threads: Vec<Thread>,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct MailLabelParams {
    /// The thread (`th7`).
    pub thread: String,
    /// Labels to set, key=value; `key=` removes one.
    #[arg(required = true, value_name = "K=V")]
    #[serde(with = "label_map")]
    #[schemars(with = "BTreeMap<String, String>")]
    pub labels: Vec<Label>,
}

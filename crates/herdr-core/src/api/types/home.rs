use super::CoreInfo;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct HomeInitParams {
    /// Public IPv4 or IPv6 address clients will use (enables the relay).
    #[arg(long, conflicts_with = "host")]
    pub ip: Option<std::net::IpAddr>,
    /// Public DNS name clients will use (enables the relay).
    #[arg(long)]
    pub host: Option<String>,
    /// Port to listen on (default: 7501 private, 443 public).
    #[arg(long)]
    pub port: Option<u16>,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct HomeMemberParams {
    /// Member name or key.
    pub member: String,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct HomeAccessParams {
    /// Member name or key.
    pub member: String,
    /// Who can open terminals here: everyone, nobody, or comma-separated members.
    #[arg(long, value_delimiter = ',')]
    #[serde(default)]
    pub inbound: Vec<String>,
    /// Allow opening or controlling terminals on other machines (off allows reporting to the parent only).
    #[arg(long)]
    pub outbound: Option<Outbound>,
}

#[derive(clap::Args, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub(crate) struct EnrollmentPolicy {
    /// Enroll a temporary sandbox (defaults to outbound off; override with `--outbound on`).
    #[arg(long, requires = "ttl")]
    #[serde(default)]
    pub temp: bool,
    /// Sandbox lifetime from joining, e.g. 30m or 4h.
    #[arg(long, requires = "temp", value_parser = crate::home::ttl)]
    pub ttl: Option<u64>,
    /// Who can open terminals there: everyone, nobody, or comma-separated members.
    #[arg(long, value_delimiter = ',')]
    #[serde(default)]
    pub inbound: Vec<String>,
    /// Allow opening or controlling terminals on other machines (off allows reporting to the parent only).
    #[arg(long)]
    #[serde(default)]
    pub outbound: Option<Outbound>,
}

impl EnrollmentPolicy {
    pub(crate) fn check(&self) -> std::io::Result<()> {
        if self.temp != self.ttl.is_some() || self.ttl == Some(0) {
            return Err(std::io::Error::other("give --temp and --ttl together"));
        }
        Ok(())
    }

    pub(crate) fn outbound_off(&self) -> bool {
        self.outbound.map_or(self.temp, |setting| matches!(setting, Outbound::Off))
    }
}

#[derive(clap::Args, Default, Serialize, Deserialize, JsonSchema)]
pub struct HomeInviteParams {
    #[command(flatten)]
    #[serde(flatten)]
    pub(crate) policy: EnrollmentPolicy,
    /// List pending unused invitations without printing their secret codes.
    #[arg(long, conflicts_with_all = ["cancel", "temp", "ttl", "inbound", "outbound"])]
    #[serde(default)]
    pub list: bool,
    /// Cancel pending unused invitations (all, or pass an id prefix from --list).
    #[arg(long, num_args = 0..=1, default_missing_value = "", conflicts_with_all = ["temp", "ttl", "inbound", "outbound"])]
    #[serde(default)]
    pub cancel: Option<String>,
    /// Query whether a specific invitation id prefix was redeemed (internal, used by `hc home add`).
    #[arg(long, hide = true, value_name = "ID", conflicts_with_all = ["temp", "ttl", "inbound", "outbound", "list", "cancel"])]
    #[serde(default)]
    pub status: Option<String>,
}

impl HomeInviteParams {
    pub(crate) fn is_restricted(&self) -> bool {
        self.policy.temp || !self.policy.inbound.is_empty() || self.policy.outbound_off()
    }
}

#[derive(Clone, Copy, clap::ValueEnum, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Outbound {
    On,
    Off,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct HomeJoinParams {
    /// An invite code (`herdr-home/0:...`) or an SSH host running the Home (e.g. `vps`).
    pub target: Option<String>,
    /// Name other members will see.
    #[arg(long)]
    pub name: Option<String>,
}

#[derive(clap::Args, Serialize, Deserialize, JsonSchema)]
pub struct HomeAddParams {
    /// Validate the add request and Home access without contacting the target. Returns an empty result.
    #[arg(skip)]
    #[serde(default)]
    pub check: bool,
    /// Copy this hc there if it is missing or incompatible.
    #[arg(skip)]
    #[serde(default)]
    pub install: bool,
    /// How ssh reaches it: `vps`, `can@10.0.0.7`, `can@10.0.0.7:2222`, a Host from ~/.ssh/config.
    #[arg(required_unless_present = "via", conflicts_with = "via")]
    pub target: Option<String>,
    /// Reach it with this command instead of ssh (same as `hc machine add --via`).
    #[arg(long, value_name = "COMMAND")]
    pub via: Option<String>,
    /// Name other Home members will see (default: the target's core name).
    #[arg(long)]
    pub name: Option<String>,
    #[command(flatten)]
    #[serde(flatten)]
    pub(crate) policy: EnrollmentPolicy,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct HomeInitResult {
    pub listening: String,
    pub qad_port: Option<u16>,
    pub relay_off: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keeps_running_after_logout: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logout_linger_user: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct HomeStopResult {
    pub stopped: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum HomeInviteResult {
    Created {
        token: String,
        id: String,
        expires_in_secs: u64,
        outbound_off: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        ssh_host: Option<String>,
    },
    Listed {
        invites: Vec<HomePendingInvite>,
    },
    Cancelled {
        cancelled: usize,
    },
    Used {
        used: bool,
        key: String,
        member: Option<HomeMember>,
    },
    Redeemed {
        used: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        missing: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        expired: Option<bool>,
    },
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HomeInbound {
    Everyone,
    Nobody,
    Selected(Vec<String>),
}

impl<'de> Deserialize<'de> for HomeInbound {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde_json::Value;
        match Value::deserialize(deserializer)? {
            Value::String(value) if value == "everyone" => Ok(Self::Everyone),
            Value::Object(mut values) if values.len() == 1 && values.contains_key("selected") => {
                let keys = values.remove("selected").expect("checked");
                serde_json::from_value(keys).map(Self::Selected).map_err(serde::de::Error::custom)
            }
            Value::String(_) | Value::Object(_) => Ok(Self::Nobody),
            other => Err(serde::de::Error::custom(format!("invalid inbound policy: {other}"))),
        }
    }
}

#[cfg(test)]
#[test]
fn a_newer_homes_unknown_inbound_policy_is_treated_as_nobody() {
    for inbound in [serde_json::json!("future"), serde_json::json!({"future": []})] {
        let list: HomeListResult = serde_json::from_value(serde_json::json!({
            "members": [{
                "name": "desk", "key": "key", "core": null, "online": true,
                "policy": {"inbound": inbound, "outbound_off": false, "expires_at": null}
            }]
        }))
        .unwrap();
        assert!(matches!(list.members[0].policy.as_ref().unwrap().inbound, HomeInbound::Nobody));
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct HomePendingInvite {
    pub id: String,
    pub expires_in_secs: u64,
    pub temp: bool,
    pub outbound_off: bool,
    pub inbound: HomeInbound,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbound_names: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct HomePolicy {
    pub inbound: HomeInbound,
    pub outbound_off: bool,
    pub expires_at: Option<u64>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct HomeMember {
    pub key: String,
    pub name: String,
    pub core: Option<CoreInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub online: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<HomePolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbound_names: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct HomeRecentJoin {
    pub name: String,
    pub key: String,
    pub kind: String,
    pub joined_at: u64,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct HomeListResult {
    pub members: Vec<HomeMember>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_joins: Option<Vec<HomeRecentJoin>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct HomeAccessResult {
    pub member: HomeMember,
    pub policy: HomePolicy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbound_names: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct HomeRemoveResult {
    pub removed: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct HomeJoinResult {
    pub joined: String,
    pub key: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum HomeAddResult {
    Added {
        /// Version reported by the installer, when hc was copied.
        #[serde(skip_serializing_if = "Option::is_none")]
        installed: Option<String>,
        added: String,
        key: String,
        target: String,
        temp: bool,
        outbound_off: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        ttl: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        expires_at: Option<u64>,
    },
    Checked {},
}

#[derive(Serialize, Deserialize, JsonSchema, clap::Args)]
pub struct HomeBlockParams {
    /// Home member name or key.
    pub member: String,
    /// Allow this member again under the Home's access rules.
    #[serde(default)]
    #[arg(long)]
    pub off: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct HomeBlockResult {
    pub key: String,
    pub blocked: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct HomeBlockedMember {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct HomeShadowedMember {
    /// Home member name hidden by the local SSH entry.
    pub member: String,
    /// Local SSH machine name colliding on the same core id.
    pub machine: String,
}

#[derive(Serialize, JsonSchema)]
pub struct HomeStatusResult {
    /// Whether this core has a saved Home enrollment.
    pub joined: bool,
    /// Home endpoint id (when joined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_id: Option<String>,
    /// Primary Home server address (`host:port`, when joined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// This core's member name in the Home (when known).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// This core's member endpoint id (when joined).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Control link state: `connected`, `offline`, or `removed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control: Option<String>,
    /// An observed compatibility problem with the control link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_error: Option<String>,
    /// Members locally blocked on this core.
    pub blocked: Vec<HomeBlockedMember>,
    /// Home members hidden by a local SSH machine with the same core id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shadowed: Vec<HomeShadowedMember>,
}

#[derive(Serialize, JsonSchema)]
pub struct HomeLeaveResult {
    /// True if a saved Home enrollment was forgotten; false if already not in a Home.
    pub left: bool,
    /// Whether the Home accepted the signed self-removal before forgetting the key locally.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_notified: Option<bool>,
    /// The departed member's name on the Home, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

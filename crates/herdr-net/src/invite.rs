use crate::encoding::{b64_decode, b64_encode};
use crate::{DEFAULT_CLOUD_URL, PairId, RelayEndpoint, VERSION_MISMATCH, hex_decode_32, hex_encode, invalid_data};
use iroh_base::EndpointId;
use std::io;

const PREFIX: &str = "herdr-invite/";
const VERSION: &str = "1";
const MAX_URL_BYTES: usize = 1024;

const FLAG_SELF_HOSTED: u8 = 0x01;
const FLAG_CUSTOM_CLOUD: u8 = 0x02;
const FLAG_CA_PIN: u8 = 0x04;
const FLAG_QAD_PORT: u8 = 0x08;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InviteMode {
    Hosted { cloud_url: String },
    SelfHosted { relay: RelayEndpoint },
}

#[derive(Clone, PartialEq, Eq)]
pub struct Invite {
    pub network_id: [u8; 32],
    pub mode: InviteMode,
    /// Where to dial. Proves nothing alone: `admin_pair_id` pins both of the admin's keys.
    pub admin_key: EndpointId,
    pub admin_pair_id: PairId,
    /// Hex. Only ever shown to the admin, after it has proved `admin_pair_id`.
    pub join_token: String,
    /// Hex. Gets the joining device through the cloud or self-hosted mirror.
    pub bootstrap_secret: String,
}

impl std::fmt::Debug for Invite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Invite").field("mode", &self.mode).field("admin_key", &self.admin_key).finish_non_exhaustive()
    }
}

impl Invite {
    /// `herdr-invite/1:` plus base64url binary, short enough for a terminal QR code.
    pub fn encode(&self) -> io::Result<String> {
        let mut flags = 0;
        let mut tail = Vec::new();
        match &self.mode {
            InviteMode::Hosted { cloud_url } => {
                let url = cloud_url.trim_end_matches('/');
                if url != DEFAULT_CLOUD_URL {
                    flags |= FLAG_CUSTOM_CLOUD;
                    write_url(&mut tail, url)?;
                }
            }
            InviteMode::SelfHosted { relay } => {
                flags |= FLAG_SELF_HOSTED;
                write_url(&mut tail, &relay.url)?;
                if let Some(pin) = &relay.ca_sha256 {
                    flags |= FLAG_CA_PIN;
                    tail.extend_from_slice(&hex_decode_32(pin)?);
                }
                if let Some(port) = relay.qad_port {
                    flags |= FLAG_QAD_PORT;
                    tail.extend_from_slice(&port.to_be_bytes());
                }
            }
        }
        let (join_token, bootstrap_secret) = (hex_decode_32(&self.join_token)?, hex_decode_32(&self.bootstrap_secret)?);
        check_distinct(&join_token, &bootstrap_secret)?;
        let mut out = vec![flags];
        for field in
            [&self.network_id, self.admin_key.as_bytes(), &self.admin_pair_id.0, &join_token, &bootstrap_secret]
        {
            out.extend_from_slice(field);
        }
        out.extend_from_slice(&tail);
        Ok(format!("{PREFIX}{VERSION}:{}", b64_encode(&out)))
    }

    pub fn decode(raw: &str) -> io::Result<Self> {
        let (version, data) = extract_token(raw)?;
        if version != VERSION {
            return Err(invalid_data(VERSION_MISMATCH));
        }
        let bytes = b64_decode(&data)?;
        let mut cursor = bytes.as_slice();
        let [flags] = take::<1>(&mut cursor)?;
        let self_hosted = flags & FLAG_SELF_HOSTED != 0;
        let allowed = if self_hosted { FLAG_SELF_HOSTED | FLAG_CA_PIN | FLAG_QAD_PORT } else { FLAG_CUSTOM_CLOUD };
        if flags & !allowed != 0 {
            return Err(invalid_data(VERSION_MISMATCH));
        }
        let network_id = take(&mut cursor)?;
        let admin_key =
            EndpointId::from_bytes(&take(&mut cursor)?).map_err(|_| invalid_data("invalid invite admin_key"))?;
        let admin_pair_id = PairId(take(&mut cursor)?);
        let (join_token, bootstrap_secret) = (take(&mut cursor)?, take(&mut cursor)?);
        check_distinct(&join_token, &bootstrap_secret)?;
        let mode = if self_hosted {
            let url = take_url(&mut cursor)?;
            let ca_sha256 =
                (flags & FLAG_CA_PIN != 0).then(|| take::<32>(&mut cursor)).transpose()?.map(|pin| hex_encode(&pin));
            let qad_port = (flags & FLAG_QAD_PORT != 0).then(|| take(&mut cursor)).transpose()?.map(u16::from_be_bytes);
            InviteMode::SelfHosted { relay: RelayEndpoint { url, qad_port, ca_sha256 } }
        } else if flags & FLAG_CUSTOM_CLOUD != 0 {
            InviteMode::Hosted { cloud_url: take_url(&mut cursor)? }
        } else {
            InviteMode::Hosted { cloud_url: DEFAULT_CLOUD_URL.into() }
        };
        if !cursor.is_empty() {
            return Err(invalid_data("unexpected trailing bytes in invite"));
        }
        Ok(Self {
            network_id,
            mode,
            admin_key,
            admin_pair_id,
            join_token: hex_encode(&join_token),
            bootstrap_secret: hex_encode(&bootstrap_secret),
        })
    }
}

/// The bootstrap secret goes to a server and the join token must never reach one.
fn check_distinct(join_token: &[u8; 32], bootstrap_secret: &[u8; 32]) -> io::Result<()> {
    if join_token == bootstrap_secret {
        return Err(invalid_data("invite bootstrap_secret must be distinct from join_token"));
    }
    Ok(())
}

/// Finds an invite in pasted text, joining lines a terminal wrapped.
fn extract_token(raw: &str) -> io::Result<(&str, String)> {
    let is_base64url = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    let err = || invalid_data("expected a herdr-invite invitation");
    let idx = raw.find(PREFIX).ok_or_else(err)?;
    let after = &raw[idx + PREFIX.len()..];
    let (version, payload) = after.split_once(':').ok_or_else(err)?;
    if version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit()) {
        return Err(err());
    }
    let mut lines = payload.lines();
    let first = lines.next().unwrap_or_default();
    let mut out: String = first.chars().take_while(|&c| is_base64url(c)).collect();
    if out.len() == first.len() {
        for line in lines {
            if line.is_empty() || !line.chars().all(is_base64url) {
                break;
            }
            out.push_str(line);
        }
    }
    Ok((version, out))
}

fn write_url(out: &mut Vec<u8>, url: &str) -> io::Result<()> {
    if url.is_empty() || url.len() > MAX_URL_BYTES {
        return Err(invalid_data(format!("invite URL must be 1..={MAX_URL_BYTES} bytes")));
    }
    out.extend_from_slice(&(url.len() as u16).to_be_bytes());
    out.extend_from_slice(url.as_bytes());
    Ok(())
}

fn take<const N: usize>(cursor: &mut &[u8]) -> io::Result<[u8; N]> {
    let (head, rest) = cursor.split_first_chunk::<N>().ok_or_else(|| invalid_data("truncated invite"))?;
    *cursor = rest;
    Ok(*head)
}

fn take_url(cursor: &mut &[u8]) -> io::Result<String> {
    let len = usize::from(u16::from_be_bytes(take(cursor)?));
    if len == 0 || len > MAX_URL_BYTES || cursor.len() < len {
        return Err(invalid_data("invalid invite URL length"));
    }
    let (head, rest) = cursor.split_at(len);
    *cursor = rest;
    std::str::from_utf8(head).map(str::to_string).map_err(|_| invalid_data("invite URL is not valid UTF-8"))
}

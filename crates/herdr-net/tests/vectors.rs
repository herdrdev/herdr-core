//! `vectors/v1.json` pins the wire formats for other implementations. After an agreed format change:
//! `HC_UPDATE_VECTORS=1 cargo test -p herdr-net --test vectors`.

use herdr_net::*;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

const PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/vectors/v1.json");
const EXPORTER: [u8; 32] = [0x5e; 32];
const ACTION: &str = "POST /api/v1/networks/abc/append?wait=1";
const BODY: &[u8] = br#"{"entry":1}"#;
const LOGIN: LoginClaim<'static> = LoginClaim {
    challenge: "challenge-1",
    hostname: "laptop",
    session: "default",
    name: "my-laptop",
    binding_hash: "abababababababababababababababababababababababababababababababab",
    network_id: "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
};

fn founder() -> Identity {
    Identity::from_seeds(&[1; 32], &[2; 32])
}

fn member() -> Identity {
    Identity::from_seeds(&[3; 32], &[4; 32])
}

fn relay(qad_port: Option<u16>, ca_sha256: Option<String>) -> RelayEndpoint {
    RelayEndpoint { url: "https://relay.example:8443".into(), qad_port, ca_sha256 }
}

fn channel(network_id: [u8; 32]) -> PeerChannel<'static> {
    let (dialer, acceptor) = (member().key(), founder().key());
    PeerChannel { network_id, dialer, acceptor, alpn: b"herdr-net/1", purpose: Purpose::Sync }
}

fn ops() -> Vec<Op> {
    let (founder, member) = (founder(), member());
    let target = member.key();
    let selected = Scope::Selected(BTreeSet::from([founder.key(), member.key()]));
    let add = |core_id, inbound, outbound, expires_at| Op::AddMember {
        key: member.key(),
        pq_key: member.public().pq_key.clone(),
        core_id,
        admin: false,
        inbound,
        outbound,
        expires_at,
    };
    vec![
        Op::Genesis {
            version: 1,
            created_at: 1_700_000_000,
            founding_admin: founder.key(),
            founding_pq_key: founder.public().pq_key.clone(),
            relays: vec![relay(Some(7842), Some("aa".repeat(32)))],
            salt: [7; 32],
        },
        add(Some("core-1".into()), Scope::Everyone, Scope::Everyone, Some(1_800_000_000)),
        Op::RevokeMember { target },
        add(None, selected.clone(), Scope::Nobody, None),
        Op::SetAdmin { target, admin: true },
        Op::SetPolicy { target, inbound: selected, outbound: Scope::Everyone },
        Op::SetExpiry { target, expires_at: None },
        Op::SetExpiry { target, expires_at: Some(1_800_000_000) },
        Op::SetRelays { relays: vec![relay(None, None)] },
    ]
}

fn invites(network_id: [u8; 32]) -> [Invite; 2] {
    let admin = founder();
    let hosted = Invite {
        network_id,
        mode: InviteMode::Hosted { cloud_url: DEFAULT_CLOUD_URL.into() },
        admin_key: admin.key(),
        admin_pair_id: admin.public().pair_id(),
        join_token: "22".repeat(32),
        bootstrap_secret: "33".repeat(32),
    };
    let relay = relay(Some(7842), Some("aa".repeat(32)));
    let self_hosted = Invite { mode: InviteMode::SelfHosted { relay }, ..hosted.clone() };
    [hosted, self_hosted]
}

fn build() -> Value {
    let (founder, member) = (founder(), member());
    let identity = |identity: &Identity, ed_seed: u8, pq_seed: u8| {
        let public = identity.public();
        json!({
            "ed_seed": hex_encode(&[ed_seed; 32]),
            "pq_seed": hex_encode(&[pq_seed; 32]),
            "ed_key": public.key,
            "pq_key": public.pq_key,
            "pair_id": hex_encode(&public.pair_id().0),
            "fingerprint": public.pair_id().fingerprint(),
        })
    };
    let ops = ops();
    let genesis = ChainEntry::sign_genesis(&ops[0], &founder).unwrap();
    let s0 = NetworkState::from_genesis(&genesis).unwrap();
    let add = ChainEntry::sign_next(&s0, &ops[1], &founder).unwrap();
    let revoke = ChainEntry::sign_next(&s0.apply_entry(&add).unwrap(), &ops[2], &founder).unwrap();
    let entry = |entry: &ChainEntry| json!({ "entry": entry, "entry_hash": hex_encode(&entry.entry_hash()), "wire_len": entry.wire_len() });
    let channel = channel(genesis.network_id);
    let auth = ApiAuth::sign(&member, ACTION, BODY, 1_700_000_000, "nonce-1".into());
    let [hosted, self_hosted] = invites(genesis.network_id);
    json!({
        "founder": identity(&founder, 1, 2),
        "member": identity(&member, 3, 4),
        "network_id": hex_encode(&genesis.network_id),
        "genesis": entry(&genesis),
        "add_member": entry(&add),
        "revoke_member": entry(&revoke),
        "payloads": ops.iter().map(|op| serde_json::to_string(op).unwrap()).collect::<Vec<_>>(),
        "peer_auth": {
            "dialer": "member",
            "acceptor": "founder",
            "alpn": "herdr-net/1",
            "purpose": Purpose::Sync as u8,
            "exporter_label": String::from_utf8_lossy(EXPORTER_LABEL),
            "exporter_context": hex_encode(&channel.exporter_context()),
            "exporter": hex_encode(&EXPORTER),
            "dialer_proof": channel.prove(Role::Dialer, &EXPORTER, &member),
            "acceptor_proof": channel.prove(Role::Acceptor, &EXPORTER, &founder),
        },
        "login": {
            "device": "member",
            "challenge": LOGIN.challenge,
            "hostname": LOGIN.hostname,
            "session": LOGIN.session,
            "name": LOGIN.name,
            "binding_hash": LOGIN.binding_hash,
            "network_id": LOGIN.network_id,
            "signature": LOGIN.sign(&member),
        },
        "api_auth": {
            "caller": "member",
            "action": ACTION,
            "body": String::from_utf8_lossy(BODY),
            "headers": BTreeMap::from(auth.headers()),
        },
        "bootstrap": { "secret": hosted.bootstrap_secret, "secret_hash": bootstrap_secret_hash(&hosted.bootstrap_secret) },
        "invite_hosted": hosted.encode().unwrap(),
        "invite_self_hosted": self_hosted.encode().unwrap(),
    })
}

/// Updates the file once, however many tests read it.
fn load() -> &'static Value {
    static VECTORS: OnceLock<Value> = OnceLock::new();
    VECTORS.get_or_init(|| {
        if std::env::var_os("HC_UPDATE_VECTORS").is_some() {
            let mut text = serde_json::to_string_pretty(&build()).unwrap();
            text.push('\n');
            std::fs::write(PATH, text).unwrap();
        }
        serde_json::from_str(&std::fs::read_to_string(PATH).unwrap()).unwrap()
    })
}

fn get<T: DeserializeOwned>(vectors: &Value, pointer: &str) -> T {
    serde_json::from_value(vectors.pointer(pointer).unwrap().clone()).unwrap()
}

/// ML-DSA signatures are randomized, so they are verified instead of compared.
fn without_pq_signatures(mut value: Value) -> Value {
    fn clear(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    if key == "pq" || key == "x-herdr-pq-sig" { *value = Value::Null } else { clear(value) }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(clear),
            _ => {}
        }
    }
    clear(&mut value);
    value
}

/// `signature` with one bit flipped, once in each half.
fn tampered(signature: &HybridSignature) -> [HybridSignature; 2] {
    [0, HybridSignature::LEN - 1].map(|at| {
        let mut bytes: [u8; HybridSignature::LEN] = signature.to_bytes().try_into().unwrap();
        bytes[at] ^= 1;
        HybridSignature::from_bytes(&bytes)
    })
}

#[test]
fn formats_match_the_vectors() {
    assert_eq!(without_pq_signatures(build()), without_pq_signatures(load().clone()));
}

#[test]
fn chain_vectors_verify_and_tampering_fails() {
    let vectors = load();
    let entries = ["genesis", "add_member", "revoke_member"].map(|name| get(vectors, &format!("/{name}/entry")));
    let state = NetworkState::replay(&entries).unwrap();
    assert_eq!(state.identity(member().key()).as_ref(), Some(member().public()));
    for at in 0..entries.len() {
        for signature in tampered(&entries[at].signature) {
            let mut forged = entries.clone();
            forged[at].signature = signature;
            assert!(NetworkState::replay(&forged).is_err(), "entry {at}");
        }
        let mut forged = entries.clone();
        forged[at].payload.push(' ');
        assert!(NetworkState::replay(&forged).is_err(), "entry {at}");
    }
}

#[test]
fn peer_proof_vectors_verify_only_for_their_own_session_role_and_purpose() {
    let vectors = load();
    let channel = channel(get::<ChainEntry>(vectors, "/genesis/entry").network_id);
    let (founder, member) = (founder(), member());
    for (role, peer, name) in [(Role::Dialer, &member, "dialer"), (Role::Acceptor, &founder, "acceptor")] {
        let proof: HybridSignature = get(vectors, &format!("/peer_auth/{name}_proof"));
        let peer = peer.public();
        channel.verify(role, &EXPORTER, peer, &proof).unwrap();
        for forged in tampered(&proof) {
            assert!(channel.verify(role, &EXPORTER, peer, &forged).is_err());
        }
        assert!(channel.verify(role, &[0; 32], peer, &proof).is_err(), "another TLS session");
        assert!(channel.verify(role.other(), &EXPORTER, peer, &proof).is_err(), "reflected to its sender");
        let join = PeerChannel { purpose: Purpose::Join, ..channel.clone() };
        assert!(join.verify(role, &EXPORTER, peer, &proof).is_err(), "another purpose");
        let other_network = PeerChannel { network_id: [0; 32], ..channel.clone() };
        assert!(other_network.verify(role, &EXPORTER, peer, &proof).is_err(), "another network");
        let wrong_pq = PublicIdentity { pq_key: Identity::generate().public().pq_key.clone(), ..peer.clone() };
        assert!(channel.verify(role, &EXPORTER, &wrong_pq, &proof).is_err(), "another ML-DSA key");
    }
}

#[test]
fn login_and_api_vectors_verify_and_tampering_fails() {
    let vectors = load();
    let device = member();
    let signature: HybridSignature = get(vectors, "/login/signature");
    LOGIN.verify(device.public(), &signature).unwrap();
    assert!(LoginClaim { hostname: "other", ..LOGIN }.verify(device.public(), &signature).is_err());
    for forged in tampered(&signature) {
        assert!(LOGIN.verify(device.public(), &forged).is_err());
    }

    let headers = vectors.pointer("/api_auth/headers").unwrap();
    let auth = ApiAuth::from_headers(|name| headers.get(name)?.as_str()).unwrap();
    auth.verify(device.public(), ACTION, BODY).unwrap();
    assert!(auth.verify(device.public(), ACTION, b"{}").is_err());
    assert!(auth.verify(device.public(), "GET /", BODY).is_err());
    assert!(auth.verify(founder().public(), ACTION, BODY).is_err());
    let changes: [fn(&mut ApiAuth); 2] = [|auth| auth.ts += 1, |auth| auth.nonce.push('2')];
    for change in changes {
        let mut forged = auth.clone();
        change(&mut forged);
        assert!(forged.verify(device.public(), ACTION, BODY).is_err());
    }
    for signature in tampered(&auth.signature) {
        assert!(ApiAuth { signature, ..auth.clone() }.verify(device.public(), ACTION, BODY).is_err());
    }
}

#[test]
fn invite_vectors_decode_from_pasted_text_and_reject_changes() {
    let vectors = load();
    let [hosted, self_hosted] = invites(get::<ChainEntry>(vectors, "/genesis/entry").network_id);
    let text: String = get(vectors, "/invite_hosted");
    assert!(text.len() <= 230, "must fit a version 9 QR code: {}", text.len());
    assert_eq!(Invite::decode(&text).unwrap(), hosted);
    assert_eq!(Invite::decode(&get::<String>(vectors, "/invite_self_hosted")).unwrap(), self_hosted);

    assert_eq!(Invite::decode(&format!("{text}\nExpires in 10m")).unwrap(), hosted);
    let (head, tail) = text.split_at(text.len() / 2);
    let wrapped = format!("Run 'hc join' on the other device:\n  {head}\n{tail}\n\nTerminal is too small");
    assert_eq!(Invite::decode(&wrapped).unwrap(), hosted);

    let custom_cloud =
        Invite { mode: InviteMode::Hosted { cloud_url: "http://127.0.0.1:8787".into() }, ..hosted.clone() };
    assert_eq!(Invite::decode(&custom_cloud.encode().unwrap()).unwrap(), custom_cloud);

    let newer = text.replacen("/1:", "/2:", 1);
    assert!(Invite::decode(&newer).unwrap_err().to_string().contains(VERSION_MISMATCH));
    // The first character holds the top six flag bits; none of those are defined.
    let unknown_flag = text.replacen("/1:A", "/1:E", 1);
    assert!(Invite::decode(&unknown_flag).unwrap_err().to_string().contains(VERSION_MISMATCH));
    assert!(Invite::decode(&format!("{text}AAAA")).unwrap_err().to_string().contains("trailing"));
    assert!(Invite::decode(&text[..text.len() - 4]).unwrap_err().to_string().contains("truncated"));

    let reused = Invite { bootstrap_secret: hosted.join_token.to_ascii_uppercase(), ..hosted };
    assert!(reused.encode().is_err());
}

/// One spelling per value: anything looser lets two implementations disagree about the same bytes.
#[test]
fn keys_and_signatures_have_one_strict_encoding() {
    let key = member().public().pq_key.to_string();
    let padded = format!("{key}=");
    let standard_alphabet = key.replace('-', "+").replace('_', "/");
    for bad in [&key[1..], &padded, &standard_alphabet, ""] {
        assert!(bad.parse::<PqPublicKey>().is_err());
    }
    let mut saved = serde_json::to_value(member()).unwrap();
    assert_eq!(serde_json::from_value::<Identity>(saved.clone()).unwrap(), member());
    saved["pq_seed"] = json!(vec![9; 32]);
    assert!(serde_json::from_value::<Identity>(saved).is_err(), "seeds from two machines");
}

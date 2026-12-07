//! An ACP v1 client running as an ordinary held program. Only this end uses
//! the PTY. The agent sees newline-delimited JSON over private pipes.
use crate::attach::{RawMode, out, read_stdin};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};

const LIMIT: usize = 4 << 20;
const PASTE: &[u8] = b"\x1b[200~";
const END: &[u8] = b"\x1b[201~";

enum Event {
    Input(Vec<u8>),
    Closed,
    Frame(Value),
    Eof,
    Error(io::Error),
}

fn frames(pipe: impl Read, tx: SyncSender<Event>) {
    let mut r = BufReader::new(pipe);
    loop {
        let mut bytes = Vec::new();
        let event = match (&mut r).take(LIMIT as u64 + 1).read_until(b'\n', &mut bytes) {
            Ok(0) => Event::Eof,
            Ok(_) if bytes.len() > LIMIT => Event::Error(io::Error::other("ACP frame too large")),
            Ok(_) => match serde_json::from_slice(&bytes) {
                Ok(frame) => Event::Frame(frame),
                Err(e) => Event::Error(e.into()),
            },
            Err(e) => Event::Error(e),
        };
        let last = !matches!(event, Event::Frame(_));
        if tx.send(event).is_err() || last {
            return;
        }
    }
}

// Agent text (including errors and tool titles) is data, never a VT control.
fn show(text: &str) {
    let clean: String = text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect();
    out(clean.replace('\n', "\r\n").as_bytes());
}

fn status(working: bool) {
    out(if working { b"\x1b]7501;state=working\x1b\\" } else { b"\x1b]7501;state=idle\x1b\\" });
}

fn field<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

fn update(u: &Value) {
    match field(u, "sessionUpdate") {
        "agent_message_chunk" if u["content"]["type"] == "text" => show(field(&u["content"], "text")),
        "tool_call" | "tool_call_update" => {
            show(&format!("\n[tool {}] {} {}\n", field(u, "toolCallId"), field(u, "title"), field(u, "status")));
        }
        "plan" => {
            for e in u["entries"].as_array().into_iter().flatten() {
                show(&format!("\n[plan: {}] {}\n", field(e, "status"), field(e, "content")));
            }
        }
        _ => {}
    }
}

fn permission(options: &Value, allow: bool) -> (Value, bool) {
    for kind in [if allow { "allow_once" } else { "reject_once" }, "reject_once"] {
        if let Some(id) = options
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|o| (o["kind"] == kind).then(|| o["optionId"].as_str()).flatten())
        {
            return (json!({"outcome":"selected","optionId":id}), kind == "allow_once");
        }
    }
    (json!({"outcome":"cancelled"}), false)
}

fn send(w: &mut impl Write, mut msg: Value) -> io::Result<()> {
    msg["jsonrpc"] = json!("2.0");
    serde_json::to_writer(&mut *w, &msg)?;
    w.write_all(b"\n")?;
    w.flush()
}

enum End {
    Terminal,
    Agent,
}

fn session(mut w: impl Write, rx: std::sync::mpsc::Receiver<Event>, allow: bool) -> io::Result<End> {
    let cwd = std::env::current_dir()?;
    send(&mut w, json!({"id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut sid = None;
    let mut next = 3u64;
    let mut pending = Some(1);
    let mut cancelling = false;
    let mut queue = VecDeque::<String>::new();
    let mut draft = Vec::new();
    let mut pasting = false;
    loop {
        let event = if sid.is_none() {
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| io::Error::other("ACP startup timed out"))?;
            rx.recv_timeout(left).map_err(io::Error::other)?
        } else {
            rx.recv().map_err(io::Error::other)?
        };
        match event {
            Event::Closed => return Ok(End::Terminal),
            Event::Eof => return Ok(End::Agent),
            Event::Error(e) => return Err(e),
            Event::Input(bytes) => {
                for b in bytes {
                    match b {
                        3 if !pasting => {
                            draft.clear();
                            if pending.is_some() && sid.is_some() && !cancelling {
                                send(&mut w, json!({"method":"session/cancel","params":{"sessionId":sid}}))?;
                                cancelling = true;
                            }
                        }
                        b'\r' | b'\n' if !pasting => {
                            let text = String::from_utf8(std::mem::take(&mut draft)).map_err(io::Error::other)?;
                            if !text.is_empty() {
                                if queue.len() >= 16 {
                                    return Err(io::Error::other("ACP prompt queue full"));
                                }
                                queue.push_back(text);
                            }
                        }
                        _ => {
                            if draft.len() >= LIMIT {
                                return Err(io::Error::other("ACP prompt too large"));
                            }
                            draft.push(b);
                            let marker = if pasting { END } else { PASTE };
                            if b == b'~' && draft.ends_with(marker) {
                                draft.truncate(draft.len() - marker.len());
                                pasting = !pasting;
                            }
                        }
                    }
                }
            }
            Event::Frame(f) => {
                if f["jsonrpc"] != "2.0" {
                    return Err(io::Error::other("invalid ACP frame"));
                }
                let p = &f["params"];
                let ours = sid.is_some() && p["sessionId"].as_str() == sid.as_deref();
                if let Some(method) = f["method"].as_str() {
                    if let Some(id) = f.get("id") {
                        let reply = if method == "session/request_permission" && ours {
                            let (outcome, granted) = if cancelling || pending.is_none() {
                                (json!({"outcome":"cancelled"}), false)
                            } else {
                                permission(&p["options"], allow)
                            };
                            let action = if granted { "allowed once" } else { "denied" };
                            show(&format!("\n[permission] {action}: {}\n", field(&p["toolCall"], "title")));
                            json!({"id":id,"result":{"outcome":outcome}})
                        } else {
                            json!({"id":id,"error":{"code":-32601,"message":"unsupported request"}})
                        };
                        send(&mut w, reply)?;
                    } else if method == "session/update" && ours {
                        update(&p["update"]);
                    }
                } else {
                    let Some(id) = f["id"].as_u64().filter(|id| pending == Some(*id)) else {
                        return Err(io::Error::other("unexpected ACP response id"));
                    };
                    pending = None;
                    if let Some(e) = f.get("error") {
                        show(&format!("\n[ACP error] {}\n", field(e, "message")));
                        if id < 3 {
                            return Err(io::Error::other("ACP startup failed"));
                        }
                        status(false);
                    } else {
                        let r = &f["result"];
                        match id {
                            1 if r["protocolVersion"] == 1 => {
                                send(
                                    &mut w,
                                    json!({"id":2,"method":"session/new","params":{"cwd":cwd,"mcpServers":[]}}),
                                )?;
                                pending = Some(2);
                            }
                            1 => return Err(io::Error::other("agent did not negotiate ACP v1")),
                            2 => {
                                sid = Some(
                                    r["sessionId"]
                                        .as_str()
                                        .ok_or_else(|| io::Error::other("missing sessionId"))?
                                        .to_owned(),
                                );
                                out(b"\x1b[?2004h");
                                status(false);
                            }
                            _ => {
                                let reason =
                                    r["stopReason"].as_str().ok_or_else(|| io::Error::other("missing stopReason"))?;
                                show(&format!("\n[ACP] {reason}\n"));
                                status(false);
                            }
                        }
                    }
                }
            }
        }
        if pending.is_none()
            && let Some(prompt) = queue.pop_front()
        {
            send(
                &mut w,
                json!({"id":next,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":prompt}]}}),
            )?;
            status(true);
            pending = Some(next);
            next += 1;
            cancelling = false;
        }
    }
}

pub(crate) fn run(command: &str, allow: bool) -> i32 {
    let _raw = RawMode::enter();
    let result = (|| -> io::Result<i32> {
        let mut child = Command::new("sh")
            .args(["-c", command])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let (tx, rx) = sync_channel(8);
        let input = tx.clone();
        std::thread::spawn(move || {
            loop {
                match read_stdin(1000) {
                    Some(bytes) if bytes.is_empty() => {}
                    Some(bytes) => {
                        if input.send(Event::Input(bytes)).is_err() {
                            break;
                        }
                    }
                    None => {
                        let _ = input.send(Event::Closed);
                        break;
                    }
                }
            }
        });
        let stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || frames(stdout, tx));
        let result = session(child.stdin.take().unwrap(), rx, allow);
        // Closing stdin is the orderly ACP shutdown. Bound the grace period:
        // a peer can close stdout without exiting.
        let deadline = Instant::now() + Duration::from_millis(500);
        let exit = loop {
            if let Some(exit) = child.try_wait()? {
                break exit;
            }
            if Instant::now() >= deadline {
                child.kill()?;
                break child.wait()?;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        result?;
        show(&format!("\n[ACP agent exited: {exit}]\n"));
        Ok(exit.code().unwrap_or(1))
    })();
    out(b"\x1b[?2004l");
    result.unwrap_or_else(|e| {
        show(&format!("\n[ACP] {e}\n"));
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_uses_offered_once_options_and_never_grants_persistent_access() {
        let always = json!([{"optionId":"a", "kind":"allow_always"}]);
        for allow in [false, true] {
            assert_eq!(permission(&always, allow), (json!({"outcome":"cancelled"}), false));
        }
        let once = json!([{"optionId":"a", "kind":"allow_always"}, {"optionId":"b", "kind":"allow_once"}]);
        assert_eq!(permission(&once, true), (json!({"outcome":"selected", "optionId":"b"}), true));
        assert_eq!(permission(&once, false), (json!({"outcome":"cancelled"}), false));
    }
}

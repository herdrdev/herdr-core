//! One browser pipe, many CDP clients. Each client gets a browser-target
//! session of its own (`Target.attachToBrowserTarget`, flat mode) and sees
//! the pipe as if it were the only one on it: its ids are rewritten to the
//! pipe's and back, messages without a session go to its own session, and
//! only sessions it opened reach it. Pure: messages in, messages out.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

pub type Client = u64;

#[derive(Debug, PartialEq)]
pub enum Out {
    Pipe(Value),
    To(Client, Value),
}

#[derive(Default)]
struct Joined {
    /// Its browser-target session, once attached.
    root: Option<String>,
    /// Every session it may address: its root and those opened from it.
    sessions: HashSet<String>,
    /// What it sent before its root session was ready.
    waiting: Vec<Value>,
}

/// A command on the pipe: who sent it, under which id.
struct Asked {
    client: Client,
    id: Value,
}

#[derive(Default)]
pub struct Mux {
    clients: HashMap<Client, Joined>,
    asked: HashMap<u64, Asked>,
    /// Our own commands (attach, detach), by pipe id: the client attaching.
    attaching: HashMap<u64, Client>,
    next: u64,
}

const ATTACH: &str = "Target.attachToBrowserTarget";

impl Mux {
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// A client arrives: its browser-target session is asked for.
    pub fn join(&mut self, client: Client) -> Out {
        self.clients.insert(client, Joined::default());
        let id = self.id();
        self.attaching.insert(id, client);
        Out::Pipe(json!({"id": id, "method": ATTACH}))
    }

    /// A client leaves: its session (and every session opened from it) ends.
    pub fn leave(&mut self, client: Client) -> Option<Out> {
        self.asked.retain(|_, a| a.client != client);
        self.attaching.retain(|_, c| *c != client);
        let root = self.clients.remove(&client)?.root?;
        let id = self.id();
        Some(Out::Pipe(json!({"id": id, "method": "Target.detachFromTarget", "params": {"sessionId": root}})))
    }

    pub fn from_client(&mut self, client: Client, mut message: Value) -> Vec<Out> {
        let Some(joined) = self.clients.get_mut(&client) else { return vec![] };
        let Some(root) = joined.root.clone() else {
            joined.waiting.push(message);
            return vec![];
        };
        let id = message["id"].clone();
        if !id.is_u64() && !id.is_i64() {
            return vec![Out::To(
                client,
                json!({"id": id, "error": {"code": -32600, "message": "a command needs a numeric id"}}),
            )];
        }
        match message["sessionId"].as_str() {
            None => message["sessionId"] = root.into(),
            Some(s) if joined.sessions.contains(s) => {}
            Some(s) => {
                let error = json!({"code": -32001, "message": format!("Session with given id not found: {s}")});
                return vec![Out::To(client, json!({"id": id, "error": error}))];
            }
        }
        let pipe_id = self.id();
        self.asked.insert(pipe_id, Asked { client, id });
        message["id"] = pipe_id.into();
        vec![Out::Pipe(message)]
    }

    /// A message from the browser: to the client it concerns, if any.
    pub fn from_browser(&mut self, mut message: Value) -> Vec<Out> {
        if let Some(pipe_id) = message["id"].as_u64() {
            if let Some(client) = self.attaching.remove(&pipe_id) {
                return self.attached(client, &message);
            }
            let Some(Asked { client, id }) = self.asked.remove(&pipe_id) else { return vec![] };
            let Some(joined) = self.clients.get_mut(&client) else { return vec![] };
            if let Some(s) = message["result"]["sessionId"].as_str() {
                joined.sessions.insert(s.to_string());
            }
            message["id"] = id;
            unroot(&mut message, joined.root.as_deref());
            return vec![Out::To(client, message)];
        }
        let Some(session) = message["sessionId"].as_str().map(String::from) else { return vec![] };
        let Some((&client, joined)) = self.clients.iter_mut().find(|(_, j)| j.sessions.contains(&session)) else {
            return vec![];
        };
        match message["method"].as_str() {
            Some("Target.attachedToTarget") => {
                if let Some(child) = message["params"]["sessionId"].as_str() {
                    joined.sessions.insert(child.to_string());
                }
            }
            Some("Target.detachedFromTarget") => {
                if let Some(child) = message["params"]["sessionId"].as_str() {
                    joined.sessions.remove(child);
                }
            }
            _ => {}
        }
        unroot(&mut message, joined.root.as_deref());
        vec![Out::To(client, message)]
    }

    fn attached(&mut self, client: Client, reply: &Value) -> Vec<Out> {
        let Some(joined) = self.clients.get_mut(&client) else { return vec![] };
        let Some(root) = reply["result"]["sessionId"].as_str() else {
            let message = reply["error"]["message"].as_str().unwrap_or("the browser refused a session");
            return vec![Out::To(client, json!({"method": "Inspector.detached", "params": {"reason": message}}))];
        };
        joined.root = Some(root.to_string());
        joined.sessions.insert(root.to_string());
        let waiting = std::mem::take(&mut joined.waiting);
        waiting.into_iter().flat_map(|m| self.from_client(client, m)).collect()
    }
}

/// The client's own session is its whole connection: it never sees that id.
fn unroot(message: &mut Value, root: Option<&str>) {
    if root.is_some()
        && message["sessionId"].as_str() == root
        && let Some(m) = message.as_object_mut()
    {
        m.remove("sessionId");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pipe(out: Vec<Out>) -> Value {
        match out.into_iter().next() {
            Some(Out::Pipe(v)) => v,
            other => panic!("expected a pipe message, got {other:?}"),
        }
    }

    fn joined(mux: &mut Mux, client: Client, root: &str) {
        let Out::Pipe(attach) = mux.join(client) else { panic!() };
        assert_eq!(attach["method"], ATTACH);
        assert!(mux.from_browser(json!({"id": attach["id"], "result": {"sessionId": root}})).is_empty());
    }

    #[test]
    fn two_clients_each_see_the_pipe_as_their_own() {
        let mut mux = Mux::default();
        joined(&mut mux, 1, "A");
        joined(&mut mux, 2, "B");
        let a = pipe(mux.from_client(1, json!({"id": 1, "method": "Target.getTargets"})));
        let b = pipe(mux.from_client(2, json!({"id": 1, "method": "Target.getTargets"})));
        assert_ne!(a["id"], b["id"], "the same client id is two pipe ids");
        assert_eq!((a["sessionId"].as_str(), b["sessionId"].as_str()), (Some("A"), Some("B")));
        let reply = mux.from_browser(json!({"id": b["id"], "sessionId": "B", "result": {"targetInfos": []}}));
        assert_eq!(reply, vec![Out::To(2, json!({"id": 1, "result": {"targetInfos": []}}))]);
    }

    #[test]
    fn sessions_belong_to_the_client_that_opened_them() {
        let mut mux = Mux::default();
        joined(&mut mux, 1, "A");
        joined(&mut mux, 2, "B");
        let event = json!({"sessionId": "A", "method": "Target.attachedToTarget", "params": {"sessionId": "P1"}});
        assert_eq!(mux.from_browser(event).len(), 1);
        let page = json!({"sessionId": "P1", "method": "Page.frameNavigated", "params": {}});
        assert!(matches!(&mux.from_browser(page)[..], [Out::To(1, _)]), "only the opener hears its page");
        let stolen = mux.from_client(2, json!({"id": 7, "sessionId": "P1", "method": "Runtime.evaluate"}));
        assert!(matches!(&stolen[..], [Out::To(2, v)] if v["error"]["code"] == -32001), "{stolen:?}");
        let mine = pipe(mux.from_client(1, json!({"id": 7, "sessionId": "P1", "method": "Runtime.evaluate"})));
        assert_eq!(mine["sessionId"], "P1");
    }

    #[test]
    fn what_a_client_sends_before_its_session_waits_and_leaving_detaches() {
        let mut mux = Mux::default();
        let Out::Pipe(attach) = mux.join(1) else { panic!() };
        assert!(mux.from_client(1, json!({"id": 1, "method": "Browser.getVersion"})).is_empty());
        let sent = mux.from_browser(json!({"id": attach["id"], "result": {"sessionId": "A"}}));
        assert_eq!(pipe(sent)["sessionId"], "A");
        let left = mux.leave(1).map(|o| pipe(vec![o]));
        assert_eq!(left.unwrap()["params"]["sessionId"], "A");
        let late = mux.from_browser(json!({"sessionId": "A", "method": "Page.loadEventFired"}));
        assert!(late.is_empty(), "nothing reaches a client that left");
    }
}

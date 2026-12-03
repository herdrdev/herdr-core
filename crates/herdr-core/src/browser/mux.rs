//! One browser pipe, many CDP clients. Each client gets a browser-target
//! session of its own (`Target.attachToBrowserTarget`, flat mode) and sees
//! the pipe as if it were the only one on it: its ids are rewritten to the
//! pipe's and back, messages without a session go to its own session, and
//! only sessions it opened reach it. Calls pass `guard::permitted`, and a
//! target a client created (or one opened from it) is that client's alone:
//! others neither see it in lists and events nor attach to it. Targets nobody
//! created through hc (the page the browser opened with) are the shared pane.
//! Pure: messages in, messages out.

use super::guard;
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
    method: String,
}

#[derive(Default)]
pub struct Mux {
    clients: HashMap<Client, Joined>,
    asked: HashMap<u64, Asked>,
    /// Our own commands (attach, detach), by pipe id: the client attaching.
    attaching: HashMap<u64, Client>,
    /// Targets a client created, by target id.
    owned: HashMap<String, Client>,
    next: u64,
}

fn refused(client: Client, id: Value, why: &str) -> Vec<Out> {
    vec![Out::To(client, json!({"id": id, "error": {"code": -32000, "message": why}}))]
}

/// The target a message is about, if any.
fn target_of(message: &Value) -> Option<&str> {
    let p = &message["params"];
    p["targetInfo"]["targetId"].as_str().or_else(|| p["targetId"].as_str())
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

    fn visible(&self, client: Client, target: &str) -> bool {
        self.owned.get(target).is_none_or(|owner| *owner == client)
    }

    /// A client leaves: its session ends, and the targets it created close.
    pub fn leave(&mut self, client: Client) -> Vec<Out> {
        self.asked.retain(|_, a| a.client != client);
        self.attaching.retain(|_, c| *c != client);
        let mine: Vec<String> = self.owned.iter().filter(|(_, c)| **c == client).map(|(t, _)| t.clone()).collect();
        let mut out = Vec::new();
        for target in mine {
            self.owned.remove(&target);
            let id = self.id();
            out.push(Out::Pipe(json!({"id": id, "method": "Target.closeTarget", "params": {"targetId": target}})));
        }
        if let Some(root) = self.clients.remove(&client).and_then(|j| j.root) {
            let id = self.id();
            out.push(Out::Pipe(json!({"id": id, "method": "Target.detachFromTarget", "params": {"sessionId": root}})));
        }
        out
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
            None => message["sessionId"] = root.clone().into(),
            Some(s) if joined.sessions.contains(s) => {}
            Some(s) => {
                let error = json!({"code": -32001, "message": format!("Session with given id not found: {s}")});
                return vec![Out::To(client, json!({"id": id, "error": error}))];
            }
        }
        let method = message["method"].as_str().unwrap_or_default().to_string();
        let on_root = message["sessionId"].as_str() == Some(root.as_str());
        if let Err(why) = guard::permitted(&method, &message["params"], on_root) {
            return refused(client, id, why);
        }
        if guard::ON_A_TARGET.contains(&method.as_str())
            && !target_of(&message).is_some_and(|t| self.visible(client, t))
        {
            return refused(client, id, "No target with given id found");
        }
        let pipe_id = self.id();
        self.asked.insert(pipe_id, Asked { client, id, method });
        message["id"] = pipe_id.into();
        vec![Out::Pipe(message)]
    }

    /// A message from the browser: to the client it concerns, if any.
    pub fn from_browser(&mut self, mut message: Value) -> Vec<Out> {
        if let Some(pipe_id) = message["id"].as_u64() {
            if let Some(client) = self.attaching.remove(&pipe_id) {
                return self.attached(client, &message);
            }
            let Some(Asked { client, id, method }) = self.asked.remove(&pipe_id) else { return vec![] };
            match method.as_str() {
                "Target.createTarget" => {
                    if let Some(target) = message["result"]["targetId"].as_str() {
                        self.owned.insert(target.to_string(), client);
                    }
                }
                "Target.getTargets" => {
                    let owned = &self.owned;
                    if let Some(list) =
                        message.get_mut("result").and_then(|r| r.get_mut("targetInfos")).and_then(Value::as_array_mut)
                    {
                        list.retain(|t| {
                            t["targetId"].as_str().is_none_or(|t| owned.get(t).is_none_or(|o| *o == client))
                        });
                    }
                }
                _ => {}
            }
            let Some(joined) = self.clients.get_mut(&client) else { return vec![] };
            if let Some(s) = message["result"]["sessionId"].as_str() {
                joined.sessions.insert(s.to_string());
            }
            message["id"] = id;
            unroot(&mut message, joined.root.as_deref());
            return vec![Out::To(client, message)];
        }
        let Some(session) = message["sessionId"].as_str().map(String::from) else { return vec![] };
        let Some(client) = self.clients.iter().find(|(_, j)| j.sessions.contains(&session)).map(|(c, _)| *c) else {
            return vec![];
        };
        if let Some(target) = target_of(&message).map(String::from)
            && message["method"].as_str().is_some_and(|m| m.starts_with("Target."))
        {
            let opener = message["params"]["targetInfo"]["openerId"].as_str();
            if let Some(owner) = opener.and_then(|o| self.owned.get(o)).copied() {
                self.owned.entry(target.clone()).or_insert(owner);
            }
            let visible = self.visible(client, &target);
            if message["method"] == "Target.targetDestroyed" {
                self.owned.remove(&target);
            }
            if !visible {
                return vec![];
            }
        }
        let Some(joined) = self.clients.get_mut(&client) else { return vec![] };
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
        let left = pipe(mux.leave(1));
        assert_eq!(left["params"]["sessionId"], "A");
        let late = mux.from_browser(json!({"sessionId": "A", "method": "Page.loadEventFired"}));
        assert!(late.is_empty(), "nothing reaches a client that left");
    }

    /// Replies from the browser to whatever the mux sent on, by pipe id.
    fn answer(mux: &mut Mux, sent: Vec<Out>, result: Value) -> Vec<Out> {
        let asked = pipe(sent);
        mux.from_browser(json!({"id": asked["id"], "sessionId": asked["sessionId"], "result": result}))
    }

    #[test]
    fn a_client_gets_nothing_of_the_targets_another_client_created() {
        let mut mux = Mux::default();
        joined(&mut mux, 1, "A");
        joined(&mut mux, 2, "B");
        let created =
            mux.from_client(1, json!({"id": 1, "method": "Target.createTarget", "params": {"url": "about:blank"}}));
        assert_eq!(answer(&mut mux, created, json!({"targetId": "T-A"})).len(), 1);
        let pane = json!({"targetId": "PANE", "type": "page"});
        let mine = json!({"targetId": "T-A", "type": "page"});

        let listed = mux.from_client(2, json!({"id": 2, "method": "Target.getTargets"}));
        let reply = answer(&mut mux, listed, json!({"targetInfos": [pane, mine]}));
        assert_eq!(
            reply,
            vec![Out::To(2, json!({"id": 2, "result": {"targetInfos": [pane]}}))],
            "B lists only the pane"
        );

        for method in ["Target.attachToTarget", "Target.closeTarget", "Target.activateTarget", "Target.getTargetInfo"] {
            let tried = mux.from_client(2, json!({"id": 3, "method": method, "params": {"targetId": "T-A"}}));
            assert!(matches!(&tried[..], [Out::To(2, v)] if v["error"].is_object()), "{method}: {tried:?}");
        }
        let created_event = json!({"sessionId": "B", "method": "Target.targetCreated", "params": {"targetInfo": mine}});
        assert!(mux.from_browser(created_event).is_empty(), "B hears nothing of A's target");
        let popup = json!({"targetId": "T-A2", "openerId": "T-A", "type": "page"});
        let opened = json!({"sessionId": "B", "method": "Target.targetCreated", "params": {"targetInfo": popup}});
        assert!(mux.from_browser(opened).is_empty(), "nor of a popup it opened");

        let attach =
            mux.from_client(1, json!({"id": 4, "method": "Target.attachToTarget", "params": {"targetId": "T-A"}}));
        assert_eq!(pipe(attach)["params"]["targetId"], "T-A", "A still reaches its own");
        let pane_attach =
            mux.from_client(2, json!({"id": 5, "method": "Target.attachToTarget", "params": {"targetId": "PANE"}}));
        assert_eq!(pipe(pane_attach)["params"]["targetId"], "PANE", "the shared pane stays reachable");

        let close = mux.leave(1);
        assert!(close.iter().any(|o| matches!(o, Out::Pipe(v) if v["method"] == "Target.closeTarget")), "{close:?}");
    }

    #[test]
    fn browser_wide_calls_never_reach_the_pipe() {
        let mut mux = Mux::default();
        joined(&mut mux, 1, "A");
        for method in ["Browser.close", "Storage.getCookies", "SystemInfo.getInfo", "Target.setAutoAttach"] {
            let tried = mux.from_client(1, json!({"id": 1, "method": method, "params": {}}));
            assert!(matches!(&tried[..], [Out::To(1, v)] if v["error"].is_object()), "{method}: {tried:?}");
        }
    }
}

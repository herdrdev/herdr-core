use super::*;

fn start(root: &std::path::Path) -> Arc<Core> {
    let paths = Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.into(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    Core::start(paths, crate::api::CoreInfo { id: "local-id".into(), name: "here".into() }).unwrap()
}

fn child(core: &Core, parent: &str) -> u32 {
    core.lock()
        .reg
        .create(
            crate::terminals::NewTerminal {
                argv: vec!["sh".into()],
                parent: Some(parent.into()),
                die_with_parent: true,
                ..Default::default()
            },
            1,
        )
        .unwrap()
}

fn join(core: &Arc<Core>, id: &str, name: &str, network: bool) -> Arc<Conn> {
    let conn = Arc::new(if network { Conn::for_network() } else { Conn::default() });
    assert!(peer_joined(core, &conn, &json!({"core":{"id":id,"name":name}})));
    conn
}

#[tokio::test]
async fn routes_follow_the_network_key_through_first_dial_and_rename() {
    let root = crate::test_tmp().join(crate::platform::random_hex());
    let core = start(&root);
    let net = format!("net:{}", iroh::SecretKey::generate().public());
    let machine: Machine = serde_json::from_value(json!({
        "name":"away","id":net,"target":net,"host":"","version":""
    }))
    .unwrap();
    core.lock().machines.push(machine.clone());
    core.lock().lines.insert(net.clone(), LineState::Connecting);
    let call = crate::api::Call { core: &core, conn: None, peer: None, plain: None, can_wait: true };
    let list = crate::api::dispatch(&call, "machine.list", json!({})).await.unwrap();
    assert_eq!(list["machines"][0]["route_id"], net);
    let err = route(&core, "machine.exec", &json!({"on":format!("core:{net}")})).err().unwrap();
    assert_eq!(err.kind, "machine_unknown");
    let Some((To::Machine(first), _)) = route(&core, "machine.exec", &json!({"on":net})).unwrap() else { panic!() };
    let conn = Arc::new(Conn::default());
    let mut pending = Box::pin(attach(&core, &conn, &first, json!({"terminal":"t7"})));
    tokio::select! {
        biased;
        _ = &mut pending => panic!("still dialing"),
        _ = tokio::task::yield_now() => {}
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let connected = Line::new(tx, &json!({}), None);
    {
        let mut st = core.lock();
        st.machines[0].id = "learned".into();
        st.machines[0].name = "renamed".into();
        crate::network::migrate_machine_id(&mut st, &net, "learned");
    }
    core.changed.notify_waiters();
    tokio::select! {
        biased;
        _ = &mut pending => panic!("binding an id did not finish dialing"),
        _ = tokio::task::yield_now() => {}
    }
    core.lock().lines.insert("learned".into(), LineState::Connected(connected.clone()));
    core.changed.notify_waiters();
    let frame = tokio::select! {
        result = &mut pending => panic!("attach ended before reply: {result:?}"),
        frame = rx.recv() => frame.unwrap(),
    };
    let request: Value = serde_json::from_slice(&frame[wire::HEADER..]).unwrap();
    connected.take_reply(json!({"id": request["id"], "result": {"channel": 9, "terminal": {"address": "t7"}}}));
    assert_eq!(pending.await.unwrap()["terminal"]["address"], "renamed/t7");
    assert_eq!(core.lock().relayed.values().next().unwrap().machine, "learned");
    for on in [net.as_str(), "core:learned"] {
        let row = crate::api::dispatch(&call, "machine.connect", json!({"machine":on})).await.unwrap();
        assert_eq!(row["name"], "renamed");
        assert_eq!(row["route_id"], net);
        assert_eq!(row["state"], "connected");
    }

    // Only SSH remains, with the same core id. Neither its name nor a reverse line is a route to the member.
    let mut ssh = machine;
    ssh.id = "learned".into();
    ssh.via = true;
    core.lock().machines[0] = ssh;
    assert_eq!(line(&core, &first).await.err().unwrap().kind, "machine_unknown");
    join(&core, "reverse", "other", false);
    for missing in [net.as_str(), "net:", "net:bad", "core:", "core:reverse", "core:missing"] {
        core.lock().machines[0].name = missing.into();
        let err = route(&core, "terminal.get", &json!({"terminal":format!("{missing}/t1")})).err().unwrap();
        assert_eq!(err.kind, "machine_unknown");
    }
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn subscriptions_follow_renames_before_and_after_the_first_mirror() {
    let root = crate::test_tmp().join(crate::platform::random_hex());
    let core = start(&root);
    let machine: Machine = serde_json::from_value(json!({
        "name":"away","id":"remote","target":"away","host":"","version":"test"
    }))
    .unwrap();
    core.lock().machines.push(machine.clone());
    let slot = Mutex::new(None);
    let call = crate::api::Call { core: &core, conn: None, peer: None, plain: Some(&slot), can_wait: true };
    let params = json!({"terminal":"core:remote/t7","children_of":"core:remote/t1"});
    crate::api::dispatch(&call, "events.subscribe", params).await.unwrap();
    let mut rx = lock(&slot).take().unwrap().rx;
    let rename = |old, new: &str| {
        let mut st = core.lock();
        st.machines[0].name = new.into();
        rename_mirror(&core, &mut st, &machine.id, old, new);
    };
    rename("away", "middle");
    mirror_replace(&core, &machine, vec![json!({"address":"t7","parent":"t1"})]);
    rename("middle", "final");
    for (kind, address) in [("created", "middle/t7"), ("removed", "middle/t7"), ("created", "final/t7")] {
        let event: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(event["params"]["type"], kind);
        assert_eq!(event["params"]["terminal"], address);
    }
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn children_wait_retries_with_the_same_remote_parent() {
    let root = crate::test_tmp().join(crate::platform::random_hex());
    let core = start(&root);
    let machine: Machine = serde_json::from_value(json!({
        "name":"away","id":"away-id","target":"away","host":"away","version":"test"
    }))
    .unwrap();
    core.lock().machines.push(machine.clone());
    let params = json!({"terminal":"local-id/t1","children":"all","timeout":1});
    let mut wait = Box::pin(forward(&core, &machine, "terminal.wait", params));
    for _ in 0..2 {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let line = Line::new(tx, &json!({}), None);
        core.lock().lines.insert(machine.id.clone(), LineState::Connected(line.clone()));
        tokio::select! {
            biased;
            result = &mut wait => panic!("wait ended early: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        let frame = rx.try_recv().unwrap();
        let request: Value = serde_json::from_slice(&frame[wire::HEADER..]).unwrap();
        assert_eq!(request["params"]["terminal"], "local-id/t1");
        assert_eq!(request["params"]["children"], "all");
        line.close();
    }
    drop(wait);
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn network_children_survive_restart_and_name_reuse() {
    let root = crate::test_tmp().join(crate::platform::random_hex());
    let core = start(&root);
    join(&core, "first", "mac", true);
    let kid = child(&core, "mac/t1");
    forget_network_peers(&core, &mut core.lock(), &Default::default());
    let replacement = join(&core, "second", "mac", true);
    let call = crate::api::Call { core: &core, conn: Some(&replacement), peer: None, plain: None, can_wait: true };
    let params = json!({"caller":"second/t1","terminal":"second/t1","children":"all","timeout":0});
    let result = crate::api::dispatch(&call, "terminal.wait", params).await.unwrap();
    assert_eq!(result["children"], json!([]));
    orphaned(&core, Some(&replacement), &json!({"parent":"second/t1"})).await.unwrap();
    assert!(core.lock().reg.terminals[&kid].is_live());
    join(&core, "first", "oldname", true);
    assert_eq!(core.lock().reg.terminals[&kid].parent.as_deref(), Some("oldname/t1"));
    {
        let mut st = core.lock();
        st.reg.finish(kid, Some(0), None, "exit", now_ms());
        core.save(&st);
    }
    core.flush_saved().await.unwrap();
    drop(core);

    let core = start(&root);
    forget_network_peers(&core, &mut core.lock(), &Default::default());
    join(&core, "first", "laptop", true);
    assert_eq!(core.lock().reg.terminals[&kid].parent.as_deref(), Some("laptop/t1"));
    core.flush_saved().await.unwrap();
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn legacy_peer_yields_machine_name_in_either_reconnect_order() {
    for machine_first in [true, false] {
        let root = crate::test_tmp().join(crate::platform::random_hex());
        let core = start(&root);
        core.lock().peers.insert("visitor".into(), Peer { name: "mac".into(), ..Default::default() });
        let kid = child(&core, "mac/t1");
        core.lock().machines.push(
            serde_json::from_value(json!({
                "name":"mac","id":"mac-id","target":"mac","host":"mac","version":"test"
            }))
            .unwrap(),
        );
        if !machine_first {
            join(&core, "visitor", "mac", false);
        }
        join(&core, "mac-id", "mac", false);
        assert_eq!(core.lock().peers["mac-id"].name, "mac");
        assert_eq!(core.lock().reg.terminals[&kid].parent.as_deref(), Some("visitor/t1"));
        if machine_first {
            join(&core, "visitor", "mac", false);
        }
        assert_eq!(core.lock().peers["visitor"].name, "visitor");
        core.flush_saved().await.unwrap();
        drop(core);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn peer_id_matching_an_alias_cannot_adopt_or_end_its_children() {
    let root = crate::test_tmp().join(crate::platform::random_hex());
    let core = start(&root);
    let first = join(&core, "first", "desk", false);
    let kid = child(&core, "desk/t1");
    let other = Arc::new(Conn::default());
    assert!(!peer_joined(&core, &other, &json!({"core":{"id":"desk","name":"other"}})));
    let notice = json!({"parent":"desk/t1"});
    assert_eq!(orphaned(&core, Some(&other), &notice).await.unwrap_err().kind, "denied");
    peer_left(&core, &first);
    {
        let mut st = core.lock();
        assert_eq!(st.reg.terminals[&kid].parent.as_deref(), Some("desk/t1"));
        assert!(st.reg.terminals[&kid].is_live());
        tell_peer(&core, &mut st, "desk/t1", &["finished".into()]);
        assert_eq!(st.peers["first"].outbox[0]["params"]["parent"], "t1");
    }
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn filtered_peer_snapshot_and_live_events_use_the_same_parent() {
    let root = crate::test_tmp().join(crate::platform::random_hex());
    let core = start(&root);
    join(&core, "mac-id", "mbp", false);
    let kid = child(&core, "mbp/t1");
    let filter = Filter { children_of: Some("mbp/t1".into()), here_only: true, ..Default::default() };
    let (tx, mut rx) = mpsc::channel(1);
    {
        let mut st = core.lock();
        assert_eq!(core.snapshot(&st, &filter)["terminals"][0]["parent"], "mac-id/t1");
        core.subscribe(&mut st, filter, Sink::Plain { tx, behind: Default::default() });
        core.emit(&mut st, "created", kid, json!({"parent":"mbp/t1"}));
    }
    let event: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
    assert_eq!(event["params"]["data"]["parent"], "mac-id/t1");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn mutual_peer_names_upgrade_saved_parents_and_keep_routes_distinct() {
    let root = crate::test_tmp().join(format!("hc-peer-{}", crate::platform::random_hex()));
    crate::platform::private_dir(&root).unwrap();
    std::fs::write(root.join("peers.json"), r#"{"mac-id":{"name":"mac-id","calls_me":"desk"}}"#).unwrap();
    let core = start(&root);
    let conn = Arc::new(Conn::default());
    let old = child(&core, "mac-id/t1");
    for (name, id) in [("mac~ab12", "mac-id"), ("other", "other-id")] {
        core.lock().machines.push(
            serde_json::from_value(json!({
                "name":name,"id":id,"target":name,"host":name,"version":"test"
            }))
            .unwrap(),
        );
    }
    let hello = json!({"core":{"id":"mac-id","name":"mac"},"calls_you":"desk"});
    assert!(peer_joined(&core, &conn, &hello));
    assert_eq!(core.lock().reg.terminals[&old].parent.as_deref(), Some("mac~ab12/t1"));
    for prefix in ["mac-id", "mac~ab12"] {
        assert_eq!(peer_address(&core, &format!("{prefix}/t1")).as_deref(), Some("mac-id/t1"));
    }
    let other = Arc::new(Conn::default());
    assert!(peer_joined(&core, &other, &json!({"core":{"id":"visitor","name":"other"}})));
    assert_eq!(core.lock().peers["visitor"].name, "visitor");
    let forged = from_peer(&core, Some(&other), json!({"caller":"mac-id/t1"}));
    assert!(forged["caller"].is_null(), "a different peer cannot claim mac's caller");
    for prefix in ["local-id", "here", "other", "other-id"] {
        assert_eq!(peer_address(&core, &format!("{prefix}/t1")), None);
    }
    peer_left(&core, &conn);
    {
        let mut st = core.lock();
        assert!(ssh_peer_claims(&st, "mac-id"));
        assert_eq!(called_there(&st, "mac~ab12/t1"), Some(("desk".into(), false)));
        tell_peer(&core, &mut st, "mac~ab12/t1", &["finished".into()]);
        assert_eq!(st.peers["mac-id"].outbox[0]["params"]["parent"], "t1");
    }
    assert!(peer_joined(&core, &conn, &hello));
    let repaired = child(&core, "mac-id/t2");
    assert!(peer_joined(&core, &conn, &hello));
    assert_eq!(core.lock().reg.terminals[&repaired].parent.as_deref(), Some("mac~ab12/t2"));
    let call = crate::api::Call { core: &core, conn: Some(&conn), peer: None, plain: None, can_wait: true };
    let params = json!({"caller":"mac-id/t1","terminal":"mac-id/t1","children":"all","timeout":1});
    let mut wait = Box::pin(crate::api::dispatch(&call, "terminal.wait", params));
    tokio::select! {
        biased;
        result = &mut wait => panic!("child still running: {result:?}"),
        _ = tokio::task::yield_now() => {}
    }
    {
        let mut st = core.lock();
        st.machines[0].name = "laptop".into();
        rename_peer(&core, &mut st, "mac-id", "laptop");
    }
    tokio::select! {
        biased;
        result = &mut wait => panic!("rename lost the child: {result:?}"),
        _ = tokio::task::yield_now() => {}
    }
    let legacy = child(&core, "mac-id/t1");
    orphaned(&core, Some(&conn), &json!({"parent":"mac-id/t1"})).await.unwrap();
    let result = wait.await.unwrap();
    assert_eq!(result["children"][0]["terminal"], crate::terminals::address(old));
    assert!(core.lock().waiting.is_empty());
    for id in [old, legacy] {
        assert!(!core.lock().reg.terminals[&id].is_live());
    }
    peer_left(&core, &conn);
    peer_left(&core, &other);
    core.flush_saved().await.unwrap();
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

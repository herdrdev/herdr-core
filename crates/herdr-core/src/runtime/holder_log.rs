use crate::terminals::Registry;
use std::collections::BTreeMap;
use std::io::{self, Write};

pub(super) fn startup(reg: &Registry, lost: &[u32]) {
    let mut counts = BTreeMap::new();
    for id in lost {
        let instance = reg.terminals[id].holder.as_deref().or(reg.holder.as_deref());
        *counts.entry(instance).or_insert(0) += 1;
    }
    for (instance, lost) in counts {
        let pid = instance.and_then(|id| reg.holder_pids.get(id)).copied();
        ended(pid, instance, "stopped_by_restart", lost, "unexpected");
    }
}

pub(super) fn ended(
    pid: Option<u32>,
    instance: Option<&str>,
    cause: impl std::fmt::Display,
    lost: usize,
    expectation: &str,
) {
    let pid = pid.map_or_else(|| "unknown".into(), |pid| pid.to_string());
    let instance = instance.unwrap_or("unknown");
    let _ = writeln!(
        io::stderr(),
        "core: holder pid={pid} instance={instance}: {cause}, live terminals lost={lost}, {expectation}"
    );
}

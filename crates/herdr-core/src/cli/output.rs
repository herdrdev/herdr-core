//! How results look to a person: rows, tables, one-line summaries.

use super::*;

/// The program's own status word, else live or how it ended, and its dot.
pub(super) fn status(t: &Value) -> (String, &'static str) {
    const HOLLOW: &str = "\x1b[2m\u{25cb}\x1b[22m";
    if t["state"] != "live" {
        let word = match (t["exit_code"].as_i64(), t["signal"].as_i64()) {
            (Some(code), _) => format!("exit {code}"),
            (_, Some(sig)) => format!("signal {sig}"),
            _ => "ended".into(),
        };
        return (word, HOLLOW);
    }
    let Some(word) = t["status"]["state"].as_str() else { return ("running".into(), HOLLOW) };
    let dot = match word {
        "working" => "\x1b[33m\u{25cf}\x1b[39m",
        "blocked" | "error" => "\x1b[31m\u{25cf}\x1b[39m",
        "done" => "\x1b[32m\u{25cf}\x1b[39m",
        _ => "\u{25cf}",
    };
    (word.into(), dot)
}

/// Who runs in a terminal: the app it reports, else its program's name.
pub(super) fn agent(t: &Value) -> String {
    let program = t["argv"][0].as_str().unwrap_or_default();
    t["status"]["app"].as_str().unwrap_or_else(|| program.rsplit(SEPARATORS).next().unwrap_or_default()).into()
}

/// Path separators of every OS a terminal can run on: Windows paths use both.
const SEPARATORS: [char; 2] = ['/', '\\'];

/// The current folder, falling back to where the terminal started.
fn cwd(t: &Value) -> Option<&str> {
    t["foreground"]["cwd"].as_str().or_else(|| t["cwd"].as_str())
}

/// The last folder of a terminal's current cwd, `~` for home.
pub(super) fn folder(t: &Value) -> String {
    let cwd = cwd(t).unwrap_or_default();
    let home = std::env::var("HOME").unwrap_or_default();
    if !home.is_empty() && cwd.trim_end_matches('/') == home.trim_end_matches('/') {
        return "~".into();
    }
    cwd.trim_end_matches(SEPARATORS).rsplit(SEPARATORS).next().filter(|f| !f.is_empty()).unwrap_or(cwd).into()
}

/// The picker's orders, Tab cycles them: last status change first (a program
/// that never reported counts from its start), what needs you first, by name.
pub(super) fn orders(terminals: &[Value]) -> Vec<(&'static str, Vec<Value>)> {
    fn recent(t: &Value) -> std::cmp::Reverse<u64> {
        std::cmp::Reverse(t["status_ms"].as_u64().or(t["created_ms"].as_u64()).unwrap_or(0))
    }
    fn need(t: &Value) -> u8 {
        match status(t).0.as_str() {
            "blocked" | "error" => 0,
            "working" => 1,
            // Done stays done after you looked (hc can't tell): no more urgent than idle.
            "done" | "idle" => 2,
            _ => 3,
        }
    }
    fn label(t: &Value) -> String {
        let name = t["name"].as_str().filter(|n| !n.is_empty()).map(String::from);
        name.or_else(|| place(t)).unwrap_or_else(|| folder(t)).to_lowercase()
    }
    let by = |order: fn(&Value, &Value) -> std::cmp::Ordering| {
        let mut sorted = terminals.to_vec();
        sorted.sort_by(order);
        sorted
    };
    vec![
        ("recent", by(|a, b| recent(a).cmp(&recent(b)))),
        ("status", by(|a, b| need(a).cmp(&need(b)).then(recent(a).cmp(&recent(b))))),
        ("name", by(|a, b| label(a).cmp(&label(b)))),
    ]
}

/// The `where` label: where a viewer put it, in words ("herdr-core / review").
pub(super) fn place(t: &Value) -> Option<String> {
    t["labels"]["where"].as_str().filter(|w| !w.is_empty()).map(Into::into)
}

/// One row per terminal, children under their parent: a status dot, the
/// address, then name, agent, template and where (else folder) lined up, and
/// the status. With `header`, a dim title row goes first (for `hc ls`; the
/// picker's rows speak for themselves).
pub(super) fn items(terminals: &[Value], header: bool) -> Vec<picker::Item> {
    const TITLES: [&str; 4] = ["NAME", "AGENT", "TEMPLATE", "WHERE"];
    let cells: Vec<[String; 4]> = terminals
        .iter()
        .map(|t| {
            let place = place(t).unwrap_or_else(|| folder(t));
            [
                t["name"].as_str().unwrap_or_default().into(),
                agent(t),
                t["template"].as_str().unwrap_or_default().into(),
                place,
            ]
        })
        .collect();
    let widths: Vec<usize> = (0..4)
        .map(|c| match cells.iter().map(|row| row[c].chars().count()).max().unwrap_or(0) {
            0 => 0,
            w if header => w.max(TITLES[c].len()),
            w => w,
        })
        .collect();
    // Template and folder are context: dimmed.
    let line = |row: &[String], dim: [bool; 4], last: &str| {
        let mut rest = String::new();
        for (c, cell) in row.iter().enumerate().filter(|(c, _)| widths[*c] > 0) {
            let pad = " ".repeat(widths[c] - cell.chars().count());
            let (on, off) = if dim[c] { ("\x1b[2m", "\x1b[22m") } else { ("", "") };
            rest.push_str(&format!("{on}{cell}{off}{pad}  "));
        }
        rest + &format!("\x1b[2m{last}\x1b[22m")
    };
    // Only built with a header: the widths fit the titles only then.
    let title = (header && !terminals.is_empty()).then(|| picker::Item {
        value: String::new(),
        mark: " ".into(),
        head: String::new(),
        rest: line(&TITLES.map(String::from), [true; 4], "STATUS"),
        short: String::new(),
        tail: "\x1b[2mSTATUS\x1b[22m".into(),
        parent: None,
    });
    let rows = terminals.iter().zip(cells).map(|(t, row)| {
        let (word, dot) = status(t);
        let place = place(t).unwrap_or_else(|| format!("{} \u{b7} {}", row[1], row[3]));
        let short =
            [row[0].as_str(), &place].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" \u{b7} ");
        picker::Item {
            value: t["address"].as_str().unwrap_or_default().into(),
            mark: dot.into(),
            head: t["address"].as_str().unwrap_or("?").into(),
            rest: line(&row, [false, false, true, false], &word),
            short,
            tail: format!("\x1b[2m{word}\x1b[22m"),
            parent: t["parent"].as_str().map(Into::into),
        }
    });
    title.into_iter().chain(rows).collect()
}

/// The facts an agent acts on; `hc get` has the full record.
pub(super) fn short(t: &Value) -> Value {
    let keep = ["address", "name", "template", "parent", "state", "turn", "exit_code", "signal", "reason", "cwd"];
    let mut out: serde_json::Map<String, Value> =
        keep.iter().filter_map(|k| t.get(*k).filter(|v| !v.is_null()).map(|v| (k.to_string(), v.clone()))).collect();
    if let Some(word) = t["status"]["state"].as_str() {
        out.insert("status".into(), word.into());
    }
    // What and where, as a person's ls shows them: agents find each other this way.
    out.insert("agent".into(), agent(t).into());
    if let Some(place) = place(t) {
        out.insert("where".into(), place.into());
    }
    Value::Object(out)
}

pub(super) fn describe_wait(r: &Value) -> String {
    let t = r["terminal"].as_str().unwrap_or("?");
    let mut lines: Vec<String> = r["children"].as_array().into_iter().flatten().map(describe_wait).collect();
    if r["reason"] == "message" || !r["from"].is_null() {
        lines.insert(0, format!("a message from {} (already in your input)", r["from"].as_str().unwrap_or("a person")));
        // A wait on one terminal, cut short: say where that one stands.
        if r["ended"] == false && lines.len() == 1 {
            let word = r["status"].as_str().unwrap_or("no status");
            lines.push(format!("{t} still running: {word}, turn {} (wait again to keep waiting)", r["turn"]));
        }
    }
    if r["reason"] == "children" && lines.is_empty() {
        return "no children are working".into();
    }
    if !lines.is_empty() {
        return lines.join("\n");
    }
    let word = r["status"].as_str().unwrap_or("no status");
    match r["reason"].as_str() {
        Some("exit") => format!("{t} exited (exit {}, turn {})", r["exit_code"], r["turn"]),
        Some("timeout") => format!("{t} still running: {word}, turn {} (wait again to keep waiting)", r["turn"]),
        Some("output") => format!("{t} printed it ({word}, turn {})", r["turn"]),
        Some("not_started") => format!("{t} hasn't started on it ({word}): hc read {t}, then hc wait {t}"),
        Some("running") => format!("{t} still running: {word}, turn {}", r["turn"]),
        _ => format!("{t} {word}, turn {}. Read: hc read {t}", r["turn"]),
    }
}

pub(super) fn summary(t: &Value) -> String {
    match t["state"].as_str() {
        Some("live") => match t["status"]["state"].as_str() {
            Some(word) => format!("live, {word} (turn {})", t["turn"]),
            None => "live".into(),
        },
        _ => {
            let reason = t["reason"].as_str().unwrap_or("finished");
            match (t["exit_code"].as_i64(), t["signal"].as_i64()) {
                (Some(code), _) => format!("finished ({reason}, exit {code})"),
                (_, Some(sig)) => format!("finished ({reason}, signal {sig})"),
                _ => format!("finished ({reason})"),
            }
        }
    }
}

pub(super) fn command(t: &Value) -> String {
    let argv: Vec<&str> = t["argv"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    argv.join(" ")
}

pub(super) fn table(r: &Value) -> String {
    let mut out = String::new();
    let cols = if std::io::stdout().is_terminal() { crate::attach::window_size().0 as usize } else { usize::MAX };
    for line in picker::table(&items(r["terminals"].as_array().map(Vec::as_slice).unwrap_or_default(), true), cols) {
        out.push_str(&line);
        out.push('\n');
    }
    if out.is_empty() {
        out.push_str("no live terminals\n");
    }
    for m in r["machines"].as_array().into_iter().flatten().filter(|m| m["state"] != "connected") {
        out.push_str(&format!("{}: {}\n", m["name"].as_str().unwrap_or("?"), line_state(m)));
    }
    match r["hidden_finished"].as_u64() {
        Some(n) if n > 0 => out.push_str(&format!("{n} finished hidden (--all)")),
        _ => {
            out.pop();
        }
    }
    out
}

/// How a machine's line is: "connected", "unreachable since 14:02 (why)", ...
pub(super) fn line_state(m: &Value) -> String {
    let since = m["since_ms"].as_u64().map(|ms| {
        let ago = crate::runtime::now_ms().saturating_sub(ms) / 1000;
        match ago {
            0..60 => format!(" for {ago}s"),
            60..3600 => format!(" for {}m", ago / 60),
            _ => format!(" for {}h", ago / 3600),
        }
    });
    let why = m["why"].as_str().map(|w| format!(" ({w})")).unwrap_or_default();
    match m["state"].as_str() {
        Some("needs_login") => {
            let keys = if cfg!(windows) { "set up its SSH keys, then " } else { "" };
            format!(
                "needs login{}: {keys}hc machine login {}",
                since.unwrap_or_default(),
                m["name"].as_str().unwrap_or("?")
            )
        }
        Some("needs_update") => {
            let hint = crate::machines::update_hint(m["name"].as_str().unwrap_or("?"), m["home"] == true);
            format!("needs an hc update: {hint}")
        }
        Some(state) => format!("{state}{}{why}", since.unwrap_or_default()),
        None => "?".into(),
    }
}

pub(super) fn describe(t: &Value) -> String {
    let labels: Vec<String> = t["labels"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
        .collect();
    let mut description = format!(
        "{} {}\n  name: {}\n  parent: {}\n  command: {}\n  cwd: {}\n  pid: {}\n  labels: {}",
        t["address"].as_str().unwrap_or("?"),
        summary(t),
        t["name"].as_str().unwrap_or("-"),
        t["parent"].as_str().unwrap_or("-"),
        command(t),
        cwd(t).unwrap_or("-"),
        t["pid"],
        if labels.is_empty() { "-".into() } else { labels.join(" ") },
    );
    if let Some(first) = t.get("first_message").filter(|f| f["sent"] == false) {
        description.push_str(&format!("\n  first message NOT sent: {}", first["reason"].as_str().unwrap_or("?")));
    }
    description
}

/// An exec's output as the program wrote it, then its exit code as ours.
pub(super) fn exec_out(r: &Value) -> ! {
    use std::io::Write;
    let bytes = |key: &str| crate::put::decode(r[key].as_str().unwrap_or_default()).unwrap_or_default();
    let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
    let _ = out.write_all(&bytes("stdout")).and_then(|_| out.flush());
    let _ = err.write_all(&bytes("stderr"));
    if r["truncated"] == true {
        let _ = writeln!(err, "[hc] output cut: kept the first 8 MB of stdout, 1 MB of stderr");
    }
    let code = match (r["timed_out"].as_bool(), r["code"].as_i64(), r["signal"].as_i64()) {
        (Some(true), _, _) => {
            let _ = writeln!(err, "[hc] timed out after {} ms: ended", r["ms"]);
            124
        }
        (_, Some(code), _) => code as i32,
        (_, _, Some(signal)) => 128 + signal as i32,
        _ => 1,
    };
    let _ = err.flush();
    std::process::exit(code)
}

pub(super) struct RenderedQr {
    pub text: String,
    pub cols: usize,
    pub rows: usize,
}

/// Renders a QR code using Unicode half-block characters so two rows fit per
/// terminal line, with a 2-module quiet zone and black-on-bright-white ANSI
/// cells so phone cameras scan reliably on both dark and light terminal themes.
pub(super) fn render_qr(data: &str) -> Option<RenderedQr> {
    let code = qrcode::QrCode::with_error_correction_level(data.as_bytes(), qrcode::EcLevel::L).ok()?;
    let width = code.width();
    let margin = 2;
    let total = width + 2 * margin;
    let dark = |x: usize, y: usize| -> bool {
        x >= margin
            && y >= margin
            && x < margin + width
            && y < margin + width
            && code[(x - margin, y - margin)] == qrcode::Color::Dark
    };
    let mut lines = Vec::with_capacity(total.div_ceil(2));
    for y in (0..total).step_by(2) {
        let mut line = String::with_capacity(total * 3 + 16);
        line.push_str("\x1b[30;107m");
        for x in 0..total {
            let top = dark(x, y);
            let bot = y + 1 < total && dark(x, y + 1);
            let ch = match (top, bot) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            line.push(ch);
        }
        line.push_str("\x1b[0m");
        lines.push(line);
    }
    let rows = lines.len();
    Some(RenderedQr { text: lines.join("\n"), cols: total, rows })
}

fn format_inbound(policy: &Value, inbound_names: Option<&Value>) -> String {
    let inbound = &policy["inbound"];
    if let Some(word) = inbound.as_str() {
        return word.into();
    }
    if let Some(selected) = inbound_names.and_then(Value::as_array).or_else(|| inbound["selected"].as_array()) {
        let names: Vec<&str> = selected.iter().filter_map(Value::as_str).collect();
        return if names.is_empty() { "nobody".into() } else { names.join(", ") };
    }
    "everyone".into()
}

pub(super) fn home_output(value: &Value, show_ssh_invite: bool, tty_size: Option<(u16, u16)>) -> String {
    if let Some(added) = value["added"].as_str() {
        let key = value["key"].as_str().unwrap_or("");
        let short = &key[..key.len().min(8)];
        return if value["temp"] == true {
            let remaining = value["expires_at"]
                .as_u64()
                .map(|exp| exp.saturating_sub(crate::runtime::now_ms() / 1000))
                .or_else(|| value["ttl"].as_u64())
                .unwrap_or(0);
            format!("Added sandbox {added} to Home (key {short}, expires in {remaining}s).")
        } else if value["outbound_off"] == true {
            format!("Added {added} to Home (key {short}, outbound off).")
        } else {
            format!("Added {added} to Home (key {short}).")
        };
    }
    if let Some(invites) = value["invites"].as_array() {
        if invites.is_empty() {
            return "No pending invitations.".into();
        }
        return invites
            .iter()
            .map(|inv| {
                let id = inv["id"].as_str().unwrap_or("?");
                let secs = inv["expires_in_secs"].as_u64().unwrap_or(0);
                let kind = if inv["temp"] == true {
                    format!("sandbox ({}s)", inv["ttl"].as_u64().unwrap_or(0))
                } else if inv["outbound_off"] == true {
                    "member (out: off)".into()
                } else {
                    "member".into()
                };
                let inbound = format_inbound(&json!({"inbound": inv["inbound"]}), inv.get("inbound_names"));
                format!("{id}  {kind:<18} in: {inbound}  expires in {secs}s")
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if let Some(cancelled) = value["cancelled"].as_u64() {
        return match cancelled {
            0 => "No pending invitations to cancel.".into(),
            1 => "Cancelled 1 pending invitation.".into(),
            n => format!("Cancelled {n} pending invitations."),
        };
    }
    if let Some(token) = value["token"].as_str() {
        let mut out = format!("Run 'hc join' on the other device and paste this code:\n  {token}");
        if show_ssh_invite && value["ssh_host"].is_string() {
            let host = value["ssh_host"].as_str().unwrap_or_default();
            out.push_str(&format!("\n\nOr over SSH:\n  hc join {host}"));
        }
        if let Some((cols, rows)) = tty_size
            && let Some(qr) = render_qr(token)
        {
            let need_rows = qr.rows + 1;
            if usize::from(cols) >= qr.cols && usize::from(rows) >= need_rows {
                out.push_str("\n\n");
                out.push_str(&qr.text);
            } else {
                out.push_str(&format!(
                    "\n\nTerminal is too small for the QR code (need at least {}x{}; make the window bigger to scan).",
                    qr.cols, need_rows
                ));
            }
        }
        return out;
    }
    if let Some(address) = value["listening"].as_str() {
        let mut human = if value["moved"] == true {
            format!("Home moved to {address}. Devices that were offline may need a new invite.")
        } else {
            format!("Home is listening on {address}.")
        };
        if value["keeps_running_after_logout"] == false {
            human.push_str(&format!(
                "\nwarning: Home stops when your last login ends. To fix it, run this once: sudo loginctl enable-linger -- {}",
                linger_user(value)
            ));
        }
        return human;
    }
    if let Some(members) = value["members"].as_array() {
        let mut out = if members.is_empty() {
            "No devices are enrolled.".into()
        } else {
            members
                .iter()
                .map(|member| {
                    let kind = if member["core"].is_null() {
                        "client"
                    } else if member["policy"]["expires_at"].is_number() {
                        "sandbox"
                    } else {
                        "core"
                    };
                    let state = if member["online"] == true { "online" } else { "offline" };
                    let inbound = format_inbound(&member["policy"], member.get("inbound_names"));
                    let outbound = if member["policy"]["outbound_off"] == true { "off" } else { "on" };
                    format!(
                        "{:<16} {:<9} {:<7}  in: {inbound}, out: {outbound}",
                        member["name"].as_str().unwrap_or_default(),
                        format!("({kind})"),
                        state,
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        if let Some(recent) = value["recent_joins"].as_array().filter(|list| !list.is_empty()) {
            out.push_str("\n\nRecent joins:");
            for entry in recent.iter().rev().take(5) {
                let name = entry["name"].as_str().unwrap_or("?");
                let kind = entry["kind"].as_str().unwrap_or("member");
                let key = entry["key"].as_str().unwrap_or("");
                let short = &key[..key.len().min(8)];
                out.push_str(&format!("\n  {name:<16} ({kind})  {short}"));
            }
        }
        if let Some(waiting) = value["waiting"].as_str() {
            out = format!("Home is not listening yet ({waiting}).\n{out}");
        }
        return out;
    }
    if let Some(name) = value["member"]["name"].as_str() {
        let outbound =
            if value["policy"]["outbound_off"] == true { "off (parent-terminal reports only)" } else { "on" };
        let inbound = format_inbound(&value["policy"], value.get("inbound_names"));
        let mut out = format!("{name} can receive connections from {inbound}. Outbound access is {outbound}.");
        if let Some(warning) = value["warning"].as_str().filter(|w| !w.is_empty()) {
            out.push_str(&format!("\nWarning: {warning}"));
        }
        return out;
    }
    if let Some(blocked) = value["blocked"].as_bool() {
        return if blocked { "Member blocked." } else { "Member unblocked." }.into();
    }
    if let Some(joined) = value["joined"].as_bool() {
        if !joined {
            return "Not joined to a Home.".into();
        }
        let name = value["name"].as_str().unwrap_or("?");
        let address = value["address"].as_str().unwrap_or("?");
        let control = value["control"].as_str().unwrap_or("offline");
        let mut out = format!("Joined Home at {address} as {name} ({control}).");
        if let Some(err) = value["control_error"].as_str() {
            out.push_str(&format!("\nControl error: {err}"));
        }
        if let Some(blocked) = value["blocked"].as_array().filter(|list| !list.is_empty()) {
            let names: Vec<&str> =
                blocked.iter().filter_map(|m| m["name"].as_str().or_else(|| m["key"].as_str())).collect();
            out.push_str(&format!("\nBlocked locally: {}", names.join(", ")));
        }
        if let Some(shadowed) = value["shadowed"].as_array().filter(|list| !list.is_empty()) {
            for entry in shadowed {
                let member = entry["member"].as_str().unwrap_or("?");
                let machine = entry["machine"].as_str().unwrap_or("?");
                out.push_str(&format!(
                    "\nHome member {member} is hidden by SSH machine {machine}; run `hc machine rm {machine}` to switch to Home"
                ));
            }
        }
        return out;
    }
    if let Some(left) = value["left"].as_bool() {
        if !left {
            return "Not joined to a Home.".into();
        }
        if value["home_notified"] == false {
            let member = value["name"].as_str().unwrap_or("<name>");
            return format!(
                "Left Home locally; local terminals are untouched. The Home could not be reached, so it still lists {member}; ask its owner to run `hc home rm {member}` before rejoining."
            );
        }
        return "Left Home; local terminals are untouched.".into();
    }
    if value["stopped"] == true {
        return "Home stopped.".into();
    }
    value.to_string()
}

//! A fake herdr-core for tests: an in-memory set of terminals that answers the
//! `hc` commands this binary runs, so a test exercises the real adapter
//! ([`crate::core`]) instead of a canned CLI.
//!
//! Only what the adapter calls is modelled: `--version`, `server status`, `ls`,
//! `get`, `run --bg`, `label`, `send`, `keys`, `read`, `kill`, `rm`. Behaviour
//! follows the real core where a test would notice: `run` answers with the
//! short row `ls` prints, `get` with the whole terminal, `send` refuses a
//! `blocked` program, and a killed terminal is `finished`.

use std::cell::{Cell, RefCell};

use anyhow::Result;

use crate::runner::{Cmd, Output, Runner};

#[derive(Debug, Clone, Default)]
pub struct Terminal {
    pub address: String,
    pub name: String,
    pub labels: std::collections::BTreeMap<String, String>,
    pub cwd: String,
    /// Optional foreground process working directory (`foreground.cwd` in `hc get`).
    pub foreground_cwd: Option<String>,
    /// What the program last said over OSC 7501: idle, working, done, blocked, error…
    pub status: Option<String>,
    /// Optional status change timestamp in Unix epoch milliseconds (`status_ms`).
    pub status_ms: Option<u64>,
    /// Optional OSC 7501 `status.app` (defaults to `"pi"` when `None`).
    pub status_app: Option<String>,
    /// Optional OSC 7501 `status.msg` (e.g. `agy` API error summary).
    pub status_msg: Option<String>,
    /// Optional override for `hc interrupt` outcome (e.g. `"still_working"`,
    /// `"unknown"`, `"exited"`). When set, `hc interrupt` returns this outcome
    /// without changing `status` or `turn` unless `"stopped"`/`"exited"`.
    pub interrupt_outcome: Option<String>,
    pub turn: u64,
    pub state: String,
    pub screen: String,
    pub argv: Vec<String>,
    /// Why core ended it, once it is `finished`; empty while it runs.
    pub reason: String,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    /// Sends still to refuse the way a terminal whose program exited does, for a
    /// pane that dies while `open` is between listing it and typing the launch
    /// (see [`FakeCore::finished_on_send`]).
    pub fail_sends: usize,
    /// When a killed program will be gone, for a terminal that takes its time
    /// to die (see [`FakeCore::dies_in`]). `None` means the kill lands at once.
    pub exits_at: Option<std::time::Instant>,
}

#[derive(Default)]
pub struct FakeCore {
    pub terminals: RefCell<Vec<Terminal>>,
    /// Every command line the adapter ran, for assertions.
    pub calls: RefCell<Vec<String>>,
    /// Raw writes sent via framed `hc connect` without Enter: `(terminal, text)`.
    pub prefilled: RefCell<Vec<(String, String)>>,
    /// When true, `hc connect` fails as unsupported so tests can verify the
    /// legacy `hc --json ls` + `hc --json get` fallback path.
    pub disable_connect: Cell<bool>,
    next: RefCell<u32>,
}

fn ok(stdout: impl Into<String>) -> Result<Output> {
    Ok(Output { code: Some(0), stdout: stdout.into(), stderr: String::new(), timed_out: false })
}

fn fail(kind: &str, message: &str) -> Result<Output> {
    let body = serde_json::json!({"error": {"kind": kind, "message": message, "hint": ""}});
    Ok(Output { code: Some(1), stdout: String::new(), stderr: body.to_string(), timed_out: false })
}

fn short(term: &Terminal) -> serde_json::Value {
    serde_json::json!({
        "address": term.address,
        "name": (!term.name.is_empty()).then(|| term.name.clone()),
        "cwd": term.cwd,
        "state": term.state,
        "status": term.status,
        "turn": term.turn,
    })
}

fn full(term: &Terminal) -> serde_json::Value {
    serde_json::json!({
        "address": term.address,
        // core reports no name for a terminal it did not name itself
        "name": (!term.name.is_empty()).then(|| term.name.clone()),
        "labels": term.labels,
        "cwd": term.cwd,
        "last_cwd": term.cwd,
        "foreground": term.foreground_cwd.as_ref().map(|cwd| serde_json::json!({"cwd": cwd})),
        "state": term.state,
        "status": term.status.as_ref().map(|state| {
            let app = term.status_app.as_deref().unwrap_or("pi");
            let mut obj = serde_json::json!({"app": app, "state": state});
            if let Some(msg) = &term.status_msg {
                obj["msg"] = serde_json::json!(msg);
            }
            obj
        }),
        "status_ms": term.status_ms,
        "turn": term.turn,
        "reported": term.status.is_some(),
        "argv": term.argv,
        // The real core writes an explicit `null` here while the terminal runs:
        // a fake that answers `""` would let a `String` field pass a test the
        // real reply fails.
        "reason": (!term.reason.is_empty()).then(|| term.reason.clone()),
        "pid": term.pid,
        "exit_code": term.exit_code,
    })
}

impl FakeCore {
    pub fn new() -> Self {
        FakeCore::default()
    }

    pub fn disable_connect(&self) {
        self.disable_connect.set(true);
    }

    /// A live terminal running `argv`, as `hc run --bg` would leave it.
    pub fn terminal(&self, name: &str, cwd: &str, labels: &[(&str, &str)]) -> Terminal {
        let mut next = self.next.borrow_mut();
        *next += 1;
        let address = format!("t{}", *next);
        let term = Terminal {
            address,
            name: name.to_string(),
            labels: labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            cwd: cwd.to_string(),
            foreground_cwd: None,
            status: None,
            status_ms: None,
            status_app: None,
            status_msg: None,
            interrupt_outcome: None,
            turn: 0,
            state: "live".into(),
            screen: String::new(),
            argv: vec!["/bin/zsh".into()],
            reason: String::new(),
            pid: None,
            exit_code: None,
            fail_sends: 0,
            exits_at: None,
        };
        self.terminals.borrow_mut().push(term.clone());
        term
    }

    /// Ends a terminal the way core does when the program dies: `ls` stops
    /// listing it, `get` keeps answering with `state: finished` and why.
    pub fn finish(&self, name: &str, reason: &str) {
        if let Some(mut term) = self.find_mut(name) {
            term.state = "finished".into();
            term.status = None;
            term.reason = reason.to_string();
            term.pid = Some(2515);
            term.exit_code = Some(1);
        }
    }

    /// Makes a killed terminal take `after` to be gone, the way a real program
    /// does: core hangs up, the process takes tens of milliseconds to exit, and
    /// until then `get`/`ls` still say `live` and `rm` is refused (`live`, "…
    /// is still running"). Without this a kill lands in the same instant, which
    /// is the shape no real program has — and the fake asserted nothing about
    /// waiting for the exit (t-0071).
    pub fn dies_in(&self, name: &str, after: std::time::Duration) {
        if let Some(mut term) = self.find_mut(name) {
            term.exits_at = Some(std::time::Instant::now() + after);
        }
    }

    /// Terminals whose program is now gone: a killed one whose grace has passed
    /// is `finished`, with the reason core reports for a hangup.
    fn expire(&self) {
        let now = std::time::Instant::now();
        for term in self.terminals.borrow_mut().iter_mut() {
            if let Some(at) = term.exits_at
                && term.state == "live"
                && now >= at
            {
                term.state = "finished".into();
                term.status = None;
                term.reason = "killed".into();
                term.pid = Some(2515);
                term.exit_code = Some(1);
                term.exits_at = None;
            }
        }
    }

    /// Makes the next `times` sends to this terminal fail the way core fails one
    /// whose program has exited — `finished`, "‹pane› has finished" — while `ls`
    /// and `get` keep answering as for a live one. That is the shape `open` sees
    /// when the pane it just listed is closed before it types the launch
    /// (my-net, 2026-11-21).
    pub fn finished_on_send(&self, name: &str, times: usize) {
        if let Some(mut term) = self.find_mut(name) {
            term.fail_sends = times;
        }
    }

    pub fn set_status(&self, name: &str, status: &str) {
        if let Some(mut term) = self.find_mut(name) {
            if term.status.as_deref() == Some("working") && status != "working" {
                term.turn += 1;
            }
            term.status = Some(status.to_string());
            term.status_msg = None;
        }
    }

    pub fn set_status_msg(&self, name: &str, status: &str, msg: &str) {
        if let Some(mut term) = self.find_mut(name) {
            if term.status.as_deref() == Some("working") && status != "working" {
                term.turn += 1;
            }
            term.status = Some(status.to_string());
            term.status_msg = Some(msg.to_string());
        }
    }

    pub fn set_status_app(&self, name: &str, app: &str) {
        if let Some(mut term) = self.find_mut(name) {
            term.status_app = Some(app.to_string());
        }
    }

    pub fn set_foreground_cwd(&self, name: &str, cwd: Option<&str>) {
        if let Some(mut term) = self.find_mut(name) {
            term.foreground_cwd = cwd.map(str::to_string);
        }
    }

    pub fn set_status_ms(&self, name: &str, ms: Option<u64>) {
        if let Some(mut term) = self.find_mut(name) {
            term.status_ms = ms;
        }
    }

    pub fn set_interrupt_outcome(&self, name: &str, outcome: Option<&str>) {
        if let Some(mut term) = self.find_mut(name) {
            term.interrupt_outcome = outcome.map(str::to_string);
        }
    }

    pub fn set_screen(&self, name: &str, text: &str) {
        if let Some(mut term) = self.find_mut(name) {
            term.screen = text.to_string();
        }
    }

    /// Puts a terminal back on the turn it was in, for the harness that keeps
    /// saying `working` after the stop key (test only: the real core advances
    /// the turn when `interrupt` lands).
    pub fn set_turn(&self, name: &str, turn: u64) {
        if let Some(mut term) = self.find_mut(name) {
            term.turn = turn;
        }
    }

    fn find(&self, id: &str) -> Option<Terminal> {
        self.terminals.borrow().iter().find(|t| t.name == id || t.address == id).cloned()
    }

    fn find_mut(&self, id: &str) -> Option<std::cell::RefMut<'_, Terminal>> {
        let index = self.terminals.borrow().iter().position(|t| t.name == id || t.address == id)?;
        let terminals = self.terminals.borrow_mut();
        Some(std::cell::RefMut::map(terminals, move |all| &mut all[index]))
    }

    /// Handles JSON-RPC 2.0 lines sent on stdin to `hc connect`.
    fn dispatch_connect(&self, stdin: &str) -> Result<Output> {
        let mut replies = Vec::new();
        for line in stdin.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(req) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                replies.push(
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": serde_json::Value::Null,
                        "error": {"code": -32700, "message": "parse error"}
                    })
                    .to_string(),
                );
                continue;
            };
            let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
            let method = req.get("method").and_then(serde_json::Value::as_str).unwrap_or_default();
            let params = req.get("params").cloned().unwrap_or_else(|| serde_json::json!({}));
            let reply = match method {
                "hello" => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "version": "0.1.23",
                        "generation": 1,
                        "methods": ["hello", "terminal.list"],
                    }
                }),
                "terminal.list" => {
                    let all = params.get("all").and_then(serde_json::Value::as_bool).unwrap_or(false);
                    let terms = self.terminals.borrow();
                    let list: Vec<serde_json::Value> = terms
                        .iter()
                        .filter(|t| all || t.state == "live")
                        .map(full)
                        .collect();
                    let hidden_finished = if all {
                        0
                    } else {
                        terms.iter().filter(|t| t.state != "live").count()
                    };
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "terminals": list,
                            "hidden_finished": hidden_finished,
                            "machines": [],
                        }
                    })
                }
                other => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": format!("method not found: {other}")}
                }),
            };
            replies.push(reply.to_string());
        }
        let mut stdout = replies.join("\n");
        if !stdout.is_empty() {
            stdout.push('\n');
        }
        ok(stdout)
    }

    /// The one call path: `hc --json <command> <args...>` (or `hc connect`).
    fn dispatch(&self, args: &[String], stdin: Option<&str>) -> Result<Output> {
        self.expire();
        let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
        let json = !args.is_empty() && args[0] == "--json";
        if json {
            args.remove(0);
        }
        match (args.first().copied().unwrap_or_default(), &args[1..]) {
            ("--version", _) => ok("hc 0.1.21\n"),
            ("server", ["status"]) => ok("{\"core\":{\"id\":\"fake\"}}\n"),
            ("connect", _) => {
                if self.disable_connect.get() {
                    return fail("unsupported", "connect disabled in fake core");
                }
                self.dispatch_connect(stdin.unwrap_or_default())
            }
            ("ls", _) => {
                let live: Vec<serde_json::Value> = self
                    .terminals
                    .borrow()
                    .iter()
                    .filter(|t| t.state == "live")
                    .map(short)
                    .collect();
                let finished = self.terminals.borrow().iter().filter(|t| t.state != "live").count();
                ok(serde_json::json!({"terminals": live, "hidden_finished": finished}).to_string())
            }
            ("get", [id]) => match self.find(id) {
                Some(term) => ok(full(&term).to_string()),
                None => fail("not_found", &format!("no terminal {id}")),
            },
            ("run", rest) => {
                let mut name = String::new();
                let mut cwd = String::new();
                let mut labels: Vec<(String, String)> = Vec::new();
                let mut index = 0;
                while index < rest.len() {
                    match rest[index] {
                        "--bg" | "--no-parent" | "--keep" => index += 1,
                        "--name" => {
                            name = rest.get(index + 1).copied().unwrap_or_default().to_string();
                            index += 2;
                        }
                        "--cwd" => {
                            cwd = rest.get(index + 1).copied().unwrap_or_default().to_string();
                            index += 2;
                        }
                        "--label" => {
                            if let Some(pair) = rest.get(index + 1)
                                && let Some((k, v)) = pair.split_once('=')
                            {
                                labels.push((k.to_string(), v.to_string()));
                            }
                            index += 2;
                        }
                        _ => index += 1,
                    }
                }
                if self.terminals.borrow().iter().any(|t| t.name == name && t.state == "live") {
                    return fail("name_conflict", &format!("a live terminal is named {name}"));
                }
                let term = self.terminal(&name, &cwd, &labels.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect::<Vec<_>>());
                ok(short(&term).to_string())
            }
            ("label", [id, pairs @ ..]) => {
                if let Some(mut term) = self.find_mut(id) {
                    for pair in pairs.iter() {
                        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                        if value.is_empty() {
                            term.labels.remove(key);
                        } else {
                            term.labels.insert(key.to_string(), value.to_string());
                        }
                    }
                    return ok(full(&term).to_string());
                }
                fail("not_found", &format!("no terminal {id}"))
            }
            ("send", [id, text @ ..]) => {
                let text = text.strip_prefix(&["--"]).unwrap_or(text);
                let Some(mut term) = self.find_mut(id) else {
                    return fail("not_found", &format!("no terminal {id}"));
                };
                if term.fail_sends > 0 {
                    term.fail_sends -= 1;
                    return fail("finished", &format!("{id} has finished"));
                }
                if term.status.as_deref() == Some("blocked") {
                    return fail("blocked", "the program is waiting for a person; pass --force to type anyway");
                }
                // The typed line: an `hp-agent` launch reports a status at once,
                // exactly as the real wrapper does.
                let line = text.join(" ");
                if line.contains("hp-agent") {
                    term.status = Some("idle".into());
                } else if term.status.is_some() {
                    term.status = Some("working".into());
                    term.turn += 1;
                }
                ok(serde_json::json!({"status": term.status, "turn": term.turn, "started": term.status.is_some()}).to_string())
            }
            ("keys", [id, keys @ ..]) => {
                let _ = keys.strip_prefix(&["--"]).unwrap_or(keys);
                match self.find(id) {
                    Some(term) => ok(serde_json::json!({"status": term.status, "turn": term.turn}).to_string()),
                    None => fail("not_found", &format!("no terminal {id}")),
                }
            }
            // `hc interrupt` presses the stop key and turns a working program
            // idle, which is one turn more (`turn += 1`), exactly as the real
            // core does (`{"key":"esc","outcome":"stopped"}`). A test that
            // wants a harness which ignored the escape sets the same turn back
            // with [`FakeCore::set_turn`].
            ("interrupt", [id]) => match self.find_mut(id) {
                Some(mut term) => {
                    if let Some(forced) = term.interrupt_outcome.clone() {
                        if matches!(forced.as_str(), "stopped" | "exited") && term.status.as_deref() == Some("working") {
                            term.status = Some("idle".into());
                            term.turn += 1;
                        }
                        return ok(serde_json::json!({"key": "esc", "outcome": forced}).to_string());
                    }
                    let working = term.status.as_deref() == Some("working");
                    if working {
                        term.status = Some("idle".into());
                        term.turn += 1;
                    }
                    let outcome = if working { "stopped" } else { "nothing_to_stop" };
                    ok(serde_json::json!({"key": "esc", "outcome": outcome}).to_string())
                }
                None => fail("not_found", &format!("no terminal {id}")),
            },
            ("read", [id, rest @ ..]) => {
                let _ = rest;
                match self.find(id) {
                    Some(term) => ok(serde_json::json!({"text": term.screen, "complete": true, "how": "screen"}).to_string()),
                    None => fail("not_found", &format!("no terminal {id}")),
                }
            }
            // The hangup lands at once, the program it hit need not: a
            // terminal with a grace still says `live` until it is gone.
            ("kill", [id]) => match self.find_mut(id) {
                Some(mut term) => {
                    if term.exits_at.is_none() {
                        term.state = "finished".into();
                        term.status = None;
                        term.reason = "killed".into();
                    }
                    ok(short(&term).to_string())
                }
                None => fail("not_found", &format!("no terminal {id}")),
            },
            ("rm", [id]) => match self.find(id) {
                // Core refuses a terminal whose program still runs, with
                // `kind: live`.
                Some(term) if term.state == "live" => fail("live", &format!("{} is still running", term.address)),
                Some(_) => {
                    self.terminals.borrow_mut().retain(|t| t.name != *id && t.address != *id);
                    ok("{\"removed\":\"\"}".to_string())
                }
                None => fail("not_found", &format!("no terminal {id}")),
            },
            (other, _) => fail("unsupported", &format!("the fake core does not model `{other}`")),
        }
    }
}

impl Runner for FakeCore {
    fn run(&self, cmd: &Cmd) -> Result<Output> {
        self.calls.borrow_mut().push(cmd.display());
        self.dispatch(&cmd.args, cmd.stdin.as_deref())
    }

    fn run_foreground(&self, cmd: &Cmd, _poll: &mut dyn FnMut() -> bool) -> Result<Option<i32>> {
        self.calls.borrow_mut().push(cmd.display());
        Ok(Some(0))
    }

    fn hc_write_raw(&self, _cmd: &Cmd, terminal: &str, bytes: &[u8]) -> Result<Output> {
        let text = String::from_utf8_lossy(bytes).into_owned();
        self.calls.borrow_mut().push(format!("hc write_raw {terminal} -- {text}"));
        match self.find(terminal) {
            Some(term) if term.state == "live" => {
                self.prefilled.borrow_mut().push((terminal.to_string(), text));
                ok("")
            }
            Some(_) => fail("finished", &format!("{terminal} has finished")),
            None => fail("not_found", &format!("no terminal {terminal}")),
        }
    }
}

/// The desktop app over a [`FakeCore`]: `herdr-app status`, `ls` and
/// `do space.new / tab.close / tab.rename`. A space it makes starts with a
/// placeholder tab (the app will not leave a space without one), and every
/// core terminal carrying `herdr.space` shows up in a tab of its own, exactly
/// as the window puts it there.
pub struct FakeApp<'a> {
    pub core: &'a FakeCore,
    /// Every command line, `herdr-app` and `hc` alike.
    pub calls: RefCell<Vec<String>>,
    /// The spaces it made: (space id, the name it was asked for).
    pub spaces: RefCell<Vec<(String, String)>>,
    /// Every `tab.rename` it was asked for: (tab id, name).
    pub renamed: RefCell<Vec<(String, String)>>,
    /// The name each tab shows; a tab it never named is called `shell`, like
    /// the placeholder tab of a Space it made.
    pub tab_names: RefCell<std::collections::BTreeMap<String, String>>,
    /// A command the window refuses, by name: how a failed rename is tested.
    pub refuse: RefCell<Option<String>>,
    next: RefCell<u32>,
}

impl<'a> FakeApp<'a> {
    pub fn new(core: &'a FakeCore) -> Self {
        FakeApp {
            core,
            calls: RefCell::new(Vec::new()),
            spaces: RefCell::new(Vec::new()),
            renamed: RefCell::new(Vec::new()),
            tab_names: RefCell::new(std::collections::BTreeMap::new()),
            refuse: RefCell::new(None),
            next: RefCell::new(0),
        }
    }

    /// A Space the window already shows, the way a person made it: a name and a
    /// terminal in it, with none of hp's labels on that terminal.
    pub fn shown_space(&self, name: &str) -> String {
        let mut next = self.next.borrow_mut();
        *next += 1;
        let space = format!("sp{next}");
        drop(next);
        self.spaces.borrow_mut().push((space.clone(), name.to_string()));
        space
    }

    /// The name each tab shows.
    fn tab_name(&self, tab: &str) -> String {
        self.tab_names.borrow().get(tab).cloned().unwrap_or_else(|| "shell".to_string())
    }

    /// The tab the window ties each core terminal to.
    fn tab_for(address: &str) -> String {
        format!("apptab-{address}")
    }

    /// `herdr-app ls`: spaces, their tabs, and the terminals in each.
    fn ls_json(&self) -> String {
        let terminals = self.core.terminals.borrow();
        let spaces: Vec<serde_json::Value> = self
            .spaces
            .borrow()
            .iter()
            .map(|(space, name)| {
                let mut tabs = Vec::new();
                for term in terminals.iter().filter(|t| t.state == "live" && t.labels.get("herdr.space") == Some(space)) {
                    let tab = term
                        .labels
                        .get("herdr.tab")
                        .filter(|id| !id.is_empty())
                        .cloned()
                        .unwrap_or_else(|| Self::tab_for(&term.address));
                    tabs.push(serde_json::json!({
                        "id": tab,
                        "name": self.tab_name(&tab),
                        "terminals": [{"terminal": term.address}],
                    }));
                }
                serde_json::json!({"id": space, "name": name, "tabs": tabs})
            })
            .collect();
        serde_json::json!({"spaces": spaces}).to_string()
    }

    fn dispatch(&self, args: &[String]) -> Result<Output> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if let Some(refused) = self.refuse.borrow().as_deref()
            && args.get(1) == Some(&refused)
        {
            return fail("refused", &format!("the window did not run {refused}"));
        }
        match args.as_slice() {
            ["status"] => ok("{\"version\":\"0.1.16\"}"),
            ["ls"] => ok(self.ls_json()),
            ["do", "space.new", rest @ ..] => {
                let name = flag(rest, "--name");
                let folder = flag(rest, "--folder");
                let tab_name = flag(rest, "--tab");
                let mut next = self.next.borrow_mut();
                *next += 1;
                let id_num = *next;
                drop(next);
                let space = format!("sp{id_num}");
                let tab = format!("tb{id_num}");
                self.spaces.borrow_mut().push((space.clone(), name));
                if !tab_name.is_empty() {
                    self.tab_names.borrow_mut().insert(tab.clone(), tab_name);
                }
                let term = self.core.terminal("", &folder, &[("herdr.space", &space), ("herdr.tab", &tab)]);
                ok(serde_json::json!({"space": space, "tab": tab, "terminal": term.address}).to_string())
            }
            ["do", "tab.new", rest @ ..] => {
                let space = flag(rest, "--space");
                let name = flag(rest, "--name");
                let folder = flag(rest, "--folder");
                if !self.spaces.borrow().iter().any(|(id, _)| *id == space) {
                    return fail("not_found", &format!("no space {space}"));
                }
                let mut next = self.next.borrow_mut();
                *next += 1;
                let tab = format!("tb{}", *next);
                drop(next);
                if !name.is_empty() {
                    self.tab_names.borrow_mut().insert(tab.clone(), name);
                }
                let term = self.core.terminal("", &folder, &[("herdr.space", &space), ("herdr.tab", &tab)]);
                ok(serde_json::json!({"space": space, "tab": tab, "terminal": term.address}).to_string())
            }
            ["do", "space.rename", rest @ ..] => {
                let id = flag(rest, "--id");
                let name = flag(rest, "--name");
                match self.spaces.borrow_mut().iter_mut().find(|(space, _)| *space == id) {
                    Some(entry) => {
                        entry.1 = name;
                        ok("{}")
                    }
                    None => fail("not_found", &format!("no space {id}")),
                }
            }
            ["do", "space.close", rest @ ..] => {
                let id = flag(rest, "--id");
                if !id.is_empty() {
                    self.spaces.borrow_mut().retain(|(space, _)| space != &id);
                    self.core
                        .terminals
                        .borrow_mut()
                        .retain(|t| t.labels.get("herdr.space").map(String::as_str) != Some(id.as_str()));
                }
                ok("{}")
            }
            ["do", "tab.close", rest @ ..] => {
                let id = flag(rest, "--id");
                if !id.is_empty() {
                    self.core
                        .terminals
                        .borrow_mut()
                        .retain(|t| t.labels.get("herdr.tab").map(String::as_str) != Some(id.as_str()));
                }
                ok("{}")
            }
            ["do", "tab.rename", rest @ ..] => {
                let id = flag(rest, "--id");
                let name = flag(rest, "--name");
                self.tab_names.borrow_mut().insert(id.clone(), name.clone());
                self.renamed.borrow_mut().push((id, name));
                ok("{}")
            }
            ["do", "agent.focus", rest @ ..] => {
                let terminal = flag(rest, "--terminal");
                if self.core.find(&terminal).is_some_and(|t| t.state == "live") {
                    ok("{}")
                } else {
                    fail("not_found", &format!("no running terminal {terminal}"))
                }
            }
            other => fail("unsupported", &format!("the fake app does not model `{}`", other.join(" "))),
        }
    }
}

/// `--name`'s value: the app takes its arguments as flags.
fn flag(args: &[&str], name: &str) -> String {
    args.iter().position(|arg| *arg == name).and_then(|at| args.get(at + 1)).copied().unwrap_or_default().to_string()
}

impl Runner for FakeApp<'_> {
    fn run(&self, cmd: &Cmd) -> Result<Output> {
        self.calls.borrow_mut().push(cmd.display());
        if cmd.program == crate::app::bin() {
            self.dispatch(&cmd.args)
        } else {
            self.core.run(cmd)
        }
    }

    fn run_foreground(&self, cmd: &Cmd, poll: &mut dyn FnMut() -> bool) -> Result<Option<i32>> {
        self.calls.borrow_mut().push(cmd.display());
        self.core.run_foreground(cmd, poll)
    }

    fn hc_write_raw(&self, cmd: &Cmd, terminal: &str, bytes: &[u8]) -> Result<Output> {
        let text = String::from_utf8_lossy(bytes).into_owned();
        self.calls.borrow_mut().push(format!("hc write_raw {terminal} -- {text}"));
        self.core.hc_write_raw(cmd, terminal, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Core, L_TAB_LABEL};

    fn core() -> (tempfile::TempDir, FakeCore) {
        (tempfile::tempdir().unwrap(), FakeCore::new())
    }

    #[test]
    fn creating_a_space_and_a_tab_yields_distinct_ids_and_live_panes() {
        let (home, fake) = core();
        let herdr = Core::new("hc", "", &fake);
        let dir = home.path();
        let first = herdr.workspace_create(dir, "Demo", "Demo").unwrap();
        let second = herdr.tab_create(&first.workspace_id, dir, "thread").unwrap();
        assert_ne!(first.pane_id, second.pane_id, "each terminal is its own pane");
        assert_ne!(first.tab_id, second.tab_id, "a tab is its own terminal");
        assert_eq!(herdr.pane_list().unwrap().len(), 2);
        assert_eq!(herdr.workspace_list().unwrap().len(), 1, "both are in one Space");
    }

    #[test]
    fn labels_are_the_tokens_the_lane_resolver_reads() {
        let (_home, fake) = core();
        let herdr = Core::new("hc", "", &fake);
        let term = fake.terminal("hp-demo-1", "/tmp/demo", &[("hp_agent", "hpc-demo"), ("hp_kind", "pi")]);
        fake.set_status("hp-demo-1", "idle");
        herdr.set_labels(&term.name, &[("hp_lane".to_string(), "c-1".to_string())]).unwrap();
        let agent = herdr.agent_list().unwrap().into_iter().find(|a| a.pane_id == "hp-demo-1").unwrap();
        assert_eq!(agent.tokens.get("hp_lane").map(String::as_str), Some("c-1"));
        assert_eq!(agent.name, "hpc-demo");
        assert!(agent.ready(), "a program that reported idle is ready");
    }

    #[test]
    fn a_prompt_is_refused_while_the_program_is_blocked() {
        let (_home, fake) = core();
        let herdr = Core::new("hc", "", &fake);
        fake.terminal("hp-demo-1", "/tmp/demo", &[("hp_agent", "hpc-demo")]);
        fake.set_status("hp-demo-1", "blocked");
        let error = herdr.agent_prompt("hp-demo-1", "hello").unwrap_err();
        assert_eq!(error.code, "agent_blocked");
        assert!(crate::core::refused_before_typing(&error));
    }

    #[test]
    fn starting_an_agent_types_the_wrapper_and_waits_for_its_first_word() {
        let (_home, fake) = core();
        let herdr = Core::new("hc", "", &fake);
        fake.terminal("hp-demo-1", "/tmp/demo", &[]);
        let agent = herdr.agent_start("hpc-demo", "pi", "hp-demo-1", &["--model".into(), "auto/x".into()]).unwrap();
        assert_eq!(agent.name, "hpc-demo");
        assert_eq!(agent.agent, "pi");
        let sent = fake.calls.borrow().iter().any(|c| c.contains("hp-agent") && c.contains("--model")).to_string();
        assert_eq!(sent, "true", "the launch line runs the wrapper, not the bare agent");
        assert_eq!(herdr.agent_kind("hp-demo-1").as_deref(), Some("pi"));
    }

    #[test]
    fn reading_returns_the_screen_the_screen_check_parses() {
        let (_home, fake) = core();
        let herdr = Core::new("hc", "", &fake);
        fake.terminal("hp-demo-1", "/tmp/demo", &[]);
        fake.set_screen("hp-demo-1", "hello\n❯ \n");
        assert_eq!(herdr.agent_read("hp-demo-1", None).unwrap(), "hello\n❯ \n");
    }

    #[test]
    fn a_thread_space_is_the_project_s_and_its_tabs_are_the_thread_ids() {
        let (home, child) = core();
        let fake = FakeApp::new(&child);
        let herdr = Core::new("hc", "", &fake);
        let space = crate::labels::threads_space_label("Herdr Projects");
        let tab = crate::labels::thread_tab_label("t-0047");
        let created = herdr.workspace_create(home.path(), &space, &tab).unwrap();
        assert_eq!(fake.spaces.borrow()[0].1, "Herdr Projects Threads", "the Space is the project's, not the thread's");
        assert!(created.tab_id.starts_with("tb"), "real shared tab id: {}", created.tab_id);
        assert_eq!(fake.tab_names.borrow().get(&created.tab_id), Some(&tab), "the app's tab carries the id too");
        let term = &child.terminals.borrow()[0];
        assert!(term.name.is_empty(), "app-created terminal has no hp-... name: {:?}", term.name);
        assert_eq!(created.pane_id, term.address, "pane_id is the terminal address");
        assert_eq!(term.labels.get("herdr.tab").map(String::as_str), Some(created.tab_id.as_str()));
        assert_eq!(term.labels.get(L_TAB_LABEL).map(String::as_str), Some("t-0047"), "the core label says the same, so there is one name");
    }

    /// A second thread joins the Space through `tab_create`, on a Space the app
    /// made: the new terminal has to carry the Space's name as well, or
    /// `workspace_list` reports the Space under an empty label as soon as it
    /// lists that terminal first, and the next thread opens a second Space.
    #[test]
    fn a_tab_created_in_an_app_space_carries_the_space_s_name() {
        let (home, child) = core();
        let fake = FakeApp::new(&child);
        let herdr = Core::new("hc", "", &fake);
        let space = crate::labels::threads_space_label("REXA");
        let first = herdr.workspace_create(home.path(), &space, "t-0001").unwrap();
        let second = herdr.tab_create(&first.workspace_id, home.path(), "t-0002").unwrap();
        let listed = herdr.workspace_list().unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].label, "REXA Threads", "the second terminal says the name too");
        assert_eq!(listed[0].pane_count, 2);
        assert!(listed[0].worktree.is_none());
        assert_eq!(second.workspace_id, first.workspace_id);
        assert_ne!(second.tab_id, first.tab_id);
    }

    /// Two worktrees in one Space: the Space is not a worktree Space, and a
    /// removal keyed on a pane takes that pane's worktree and no other.
    #[test]
    fn a_space_holding_two_worktrees_is_not_a_worktree_space() {
        let (_home, fake) = core();
        let herdr = Core::new("hc", "", &fake);
        let one = herdr.workspace_create(std::path::Path::new("/tmp"), "Demo Threads", "t-0001").unwrap();
        let two = herdr.tab_create(&one.workspace_id, std::path::Path::new("/tmp"), "t-0002").unwrap();
        herdr.worktree_mark(&one.pane_id, "/wt/a").unwrap();
        herdr.worktree_mark(&two.pane_id, "/wt/b").unwrap();
        let listed = herdr.workspace_list().unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].worktree.is_none(), "many worktrees at once, so this Space is not one of them");
        // One worktree alone: still a worktree Space, as before.
        let alone = core().1;
        let herdr = Core::new("hc", "", &alone);
        herdr.workspace_create(std::path::Path::new("/tmp"), "old", "t-0001").unwrap();
        let pane = herdr.pane_list().unwrap()[0].pane_id.clone();
        herdr.worktree_mark(&pane, "/wt/only").unwrap();
        assert!(herdr.workspace_list().unwrap()[0].worktree.is_some());
    }

    #[test]
    fn a_project_space_keeps_its_coordinator_tab() {
        let (home, child) = core();
        let fake = FakeApp::new(&child);
        let herdr = Core::new("hc", "", &fake);
        let created = herdr.workspace_create(home.path(), "Herdr Projects", "coordinator").unwrap();
        assert_eq!(fake.spaces.borrow()[0].1, "Herdr Projects", "the Space is the project, not the tab");
        assert!(created.tab_id.starts_with("tb"), "real shared tab id: {}", created.tab_id);
        assert_eq!(fake.tab_names.borrow().get(&created.tab_id).map(String::as_str), Some("coordinator"));
        let term = &child.terminals.borrow()[0];
        assert!(term.name.is_empty(), "app-created terminal has no hp-... name: {:?}", term.name);
        assert_eq!(created.pane_id, term.address);
        assert_eq!(term.labels.get(L_TAB_LABEL).map(String::as_str), Some("coordinator"));
    }
}

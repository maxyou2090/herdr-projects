//! Local session evidence for profile switching and reply previews. The AGY search index exports
//! text only. Its native trajectory and Pi's native JSONL remain with their CLIs.
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::paths::Ctx;
use crate::runner::Cmd;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Store {
    pub path: PathBuf,
    // A comparison token for the login observed at capture time. The summary
    // database does not establish which login created a legacy conversation.
    account: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Origin {
    pub kind: String,
    pub profile: String,
    pub id: String,
    pub store: Option<Store>,
}

fn json_prefix(path: &Path, limit: u64, first_line: bool) -> Option<Value> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut reader = BufReader::new(fs::File::open(path).ok()?).take(limit);
    let mut bytes = Vec::new();
    if first_line {
        reader.read_until(b'\n', &mut bytes).ok()?;
    } else {
        reader.read_to_end(&mut bytes).ok()?;
    }
    serde_json::from_slice(&bytes).ok()
}

fn setting(args: &[String], flag: &str) -> Option<PathBuf> {
    args.iter().enumerate().find_map(|(i, arg)| {
        if arg == flag {
            args.get(i + 1).map(PathBuf::from)
        } else {
            arg.strip_prefix(flag)?.strip_prefix('=').map(PathBuf::from)
        }
    })
}

pub(crate) fn store(ctx: &Ctx, kind: &str, cwd: &str, args: &[String]) -> Option<Store> {
    let (path, account) = match kind {
        "agy" => {
            let path = ctx.env.home.join(".gemini/antigravity-cli");
            let auth = json_prefix(&path.join("antigravity-oauth-token"), 128 * 1024, false);
            let account = auth
                .as_ref()
                .and_then(|value| value["id_token_email"].as_str())
                .filter(|email| !email.trim().is_empty())
                .map(|email| {
                    crate::thread::sha256_hex(email.trim().to_ascii_lowercase().as_bytes())
                });
            (path, account)
        }
        "pi" => {
            let agent = setting(args, "--agent-dir")
                .or_else(|| ctx.env.var("PI_CODING_AGENT_DIR").map(PathBuf::from))
                .unwrap_or_else(|| ctx.env.home.join(".pi/agent"));
            let explicit = setting(args, "--session-dir")
                .or_else(|| {
                    ctx.env
                        .var("PI_CODING_AGENT_SESSION_DIR")
                        .map(PathBuf::from)
                })
                .or_else(|| {
                    let settings = json_prefix(&agent.join("settings.json"), 128 * 1024, false)?;
                    settings["sessionDir"].as_str().map(PathBuf::from)
                });
            let path = explicit.unwrap_or_else(|| {
                let encoded = cwd
                    .trim_start_matches(['/', '\\'])
                    .replace(['/', '\\', ':'], "-");
                agent.join("sessions").join(format!("--{encoded}--"))
            });
            (path, None)
        }
        "codex" => {
            let path = ctx
                .env
                .var("CODEX_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| ctx.env.home.join(".codex"));
            (path.join("sessions"), None)
        }
        _ => return None,
    };
    let path = if path.is_absolute() {
        path
    } else {
        Path::new(cwd).join(path)
    };
    Some(Store {
        path: path.canonicalize().ok()?,
        account,
    })
}

fn is_executable(arg: &str, name: &str) -> bool {
    Path::new(arg).file_name().is_some_and(|part| part == name)
}

fn is_script_runtime(arg: &str) -> bool {
    matches!(
        Path::new(arg).file_name().and_then(|part| part.to_str()),
        Some("node" | "bun" | "deno")
    )
}

pub(crate) fn running_store(ctx: &Ctx, kind: &str, cwd: &str, argv: &[String]) -> Option<Store> {
    if kind == "agy" {
        return store(ctx, kind, cwd, &[]);
    }
    let (program, args) = argv.split_first()?;
    let expected = crate::profiles::executable(kind);
    let flags = if is_executable(program, "hp-agent") {
        let (child, flags) = args.split_first()?;
        if !is_executable(child, expected) {
            return None;
        }
        flags
    } else if is_executable(program, expected) {
        args
    } else if is_script_runtime(program) {
        let (script, flags) = args.split_first()?;
        if !is_executable(script, expected) {
            return None;
        }
        flags
    } else {
        return None;
    };
    if kind == "pi"
        && let Some(session) =
            setting(flags, "--session").filter(|p| p.is_absolute() && p.is_file())
    {
        let header = json_prefix(&session, 256 * 1024, true)?;
        if header["type"] == "session"
            && header["cwd"]
                .as_str()
                .is_some_and(|p| same_dir(Path::new(p), Path::new(cwd)))
        {
            return Some(Store {
                path: session.canonicalize().ok()?.parent()?.into(),
                account: None,
            });
        }
        return None;
    }
    store(ctx, kind, cwd, flags)
}

// Match the managed wrapper and a single direct child of the expected harness.
fn harness_pid(ctx: &Ctx, kind: &str, pid: u32, argv: &[String], timeout: Duration) -> Option<u32> {
    let expected = crate::profiles::executable(kind);
    let (program, args) = argv.split_first()?;
    if is_executable(program, expected) {
        Some(pid)
    } else if is_executable(program, "hp-agent") && is_executable(args.first()?, expected) {
        let out = ctx
            .runner
            .run(&Cmd::new("ps", timeout).args(["-axo", "pid=,ppid=,comm="]))
            .ok()?;
        if !out.success() {
            return None;
        }
        let mut children = out.stdout.lines().filter_map(|line| {
            let rest = line.trim_start();
            let (child_str, rest) = rest.split_once(char::is_whitespace)?;
            let rest = rest.trim_start();
            let (parent_str, rest) = rest.split_once(char::is_whitespace)?;
            let comm = rest.trim();
            let child = child_str.parse::<u32>().ok()?;
            let parent = parent_str.parse::<u32>().ok()?;
            (parent == pid && !comm.is_empty() && is_executable(comm, expected)).then_some(child)
        });
        let child = children.next()?;
        if children.next().is_some() {
            return None;
        }
        Some(child)
    } else {
        None
    }
}

pub(crate) fn running_codex_id(
    ctx: &Ctx,
    saved: &Store,
    cwd: &str,
    pid: u32,
    argv: &[String],
    deadline: Instant,
) -> Option<String> {
    let budget = || {
        deadline.checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .map(|left| left.min(Duration::from_secs(2)))
    };
    let pid = harness_pid(ctx, "codex", pid, argv, budget()?)?;
    let out = ctx
        .runner
        .run(&Cmd::new("lsof", budget()?).args(["-nP", "-a", "-p", &pid.to_string(), "-FafDin"]))
        .ok()?;
    if !out.success() {
        return None;
    }
    let mut writable = false;
    let mut device = None;
    let mut inode = None;
    let mut rollouts = Vec::new();
    for line in out.stdout.lines() {
        if line.starts_with('f') {
            writable = false;
            device = None;
            inode = None;
        } else if let Some(access) = line.strip_prefix('a') {
            writable = matches!(access, "w" | "u");
        } else if let Some(value) = line.strip_prefix('D') {
            device = u64::from_str_radix(value.strip_prefix("0x").unwrap_or(value), 16).ok();
        } else if let Some(value) = line.strip_prefix('i') {
            inode = value.parse::<u64>().ok();
        } else if writable && let Some(name) = line.strip_prefix('n') {
            let path = Path::new(name);
            let file = Path::new(name.strip_suffix(" (deleted)").unwrap_or(name));
            if file.file_name().and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
            {
                rollouts.push((path, device?, inode?));
            }
        }
    }
    rollouts.sort_unstable();
    rollouts.dedup();
    let [(path, device, inode)] = rollouts.as_slice() else {
        return None;
    };
    if !path.starts_with(&saved.path) || path.canonicalize().ok()? != *path {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.dev() != *device || meta.ino() != *inode {
        return None;
    }
    let header = read_session_header(&file)?;
    let id = header["payload"]["id"].as_str()?;
    (crate::agents::is_uuid(id)
        && path.file_name()?.to_str()?.ends_with(&format!("-{id}.jsonl"))
        && session_header_matches(&header, Some(id), cwd, true))
        .then(|| id.to_owned())
}

/// Pi reads `--session <path>` synchronously on startup (failing if invalid)
/// and does not hold the JSONL file open or publish `hp_session` until a bash
/// tool runs `hp`. Confirm the live Pi process and verify the exact session
/// file header inside the target store.
pub(crate) fn running_pi_id(
    ctx: &Ctx,
    saved: &Store,
    cwd: &str,
    pid: u32,
    argv: &[String],
    deadline: Instant,
) -> Option<String> {
    let budget = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .map(|left| left.min(Duration::from_secs(2)))
    };
    let _pi_pid = harness_pid(ctx, "pi", pid, argv, budget()?)?;
    let is_executable =
        |arg: &str, name: &str| Path::new(arg).file_name().is_some_and(|part| part == name);
    let (program, args) = argv.split_first()?;
    let expected = crate::profiles::executable("pi");
    let flags = if is_executable(program, "hp-agent") {
        let (child, flags) = args.split_first()?;
        if !is_executable(child, expected) {
            return None;
        }
        flags
    } else if is_executable(program, expected) {
        args
    } else {
        return None;
    };
    if flags.iter().any(|arg| arg == "--no-session") {
        return None;
    }
    let session = setting(flags, "--session").filter(|p| p.is_absolute() && p.is_file())?;
    let canonical = session.canonicalize().ok()?;
    if !canonical.starts_with(&saved.path) {
        return None;
    }
    let header = json_prefix(&canonical, SESSION_HEADER_BYTES, true)?;
    let id = header["id"].as_str()?;
    if id.is_empty() || id.contains(['/', '\\']) {
        return None;
    }
    session_header_matches(&header, Some(id), cwd, false).then(|| id.to_owned())
}

/// With quota failures there may be no tool invocation to publish hp_session.
/// Read only a per-invocation log held open by the verified foreground AGY
/// process (or its direct AGY child when hp-agent is the foreground wrapper).
/// A shared log, a closed log and workspace recency cannot identify a pane.
pub(crate) fn running_agy_id(
    ctx: &Ctx,
    saved: Option<&Store>,
    cwd: &str,
    pid: u32,
    argv: &[String],
) -> Option<String> {
    let saved = saved?;
    let pid = harness_pid(ctx, "agy", pid, argv, Duration::from_secs(2))?;
    let out = ctx
        .runner
        .run(&Cmd::new("lsof", Duration::from_secs(2)).args([
            "-nP", "-a", "-p", &pid.to_string(), "-Fain",
        ]))
        .ok()?;
    if !out.success() {
        return None;
    }
    let log_dir = saved.path.join("log");
    let mut writable = false;
    let mut inode = None;
    let mut paths = out
        .stdout
        .lines()
        .filter_map(|line| {
            if line.starts_with('f') {
                writable = false;
                inode = None;
            } else if let Some(access) = line.strip_prefix('a') {
                writable = matches!(access, "w" | "u");
            } else if let Some(value) = line.strip_prefix('i') {
                inode = value.parse::<u64>().ok();
            }
            let path = Path::new(line.strip_prefix('n')?);
            let name = path.file_name()?.to_str()?;
            (writable
                && path.parent() == Some(log_dir.as_path())
                && name.starts_with("cli-")
                && name.ends_with(".log"))
            .then_some((path, inode?))
        })
        .collect::<Vec<_>>();
    paths.sort_unstable();
    paths.dedup();
    let [(path, inode)] = paths.as_slice() else {
        return None;
    };
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.ino() != *inode || meta.len() > 8 * 1024 * 1024 {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    if file.metadata().ok()?.ino() != *inode {
        return None;
    }
    let backend_prefix = "Creating CLI server backend: product=antigravity workspaceDirs=[";
    let app_data_suffix = format!("] appDataDir={} ", saved.path.display());
    let mut reader = BufReader::new(file.take(meta.len()));
    let mut buf = Vec::new();
    let mut backend = false;
    let mut id = None;
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).ok()?;
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\r', '\n']);
        let Some((header, message)) = line.split_once("] ") else {
            continue;
        };
        if !header.contains(" server.go:") {
            continue;
        }
        if message.starts_with("Creating CLI server backend:") {
            let matched = message
                .strip_prefix(backend_prefix)
                .and_then(|rest| rest.split_once(&app_data_suffix))
                .is_some_and(|(workspace_dir, _)| same_dir(Path::new(workspace_dir), Path::new(cwd)));
            if backend || !matched {
                return None;
            }
            backend = true;
        }
        let Some(value) = message.strip_prefix("Starting conversation update stream for ") else {
            continue;
        };
        let value = value.trim();
        if !backend
            || !crate::agents::is_agy_session_id(value)
            || id.as_deref().is_some_and(|previous| previous != value)
        {
            return None;
        }
        id = Some(value.to_owned());
    }
    let id = id?;
    let origin = Origin {
        id: id.clone(),
        store: Some(saved.clone()),
        ..Origin::default()
    };
    verified_agy_store(ctx, &origin, cwd).ok()?;
    Some(id)
}

/// AGY migrated OAuth tokens from plaintext `antigravity-oauth-token` to OS
/// keyring unified auth, leaving `~/.gemini/antigravity-unified-session` as a
/// marker file. Accept `account: None` only when that unified session marker
/// is present and no legacy plaintext token file exists.
fn agy_unified_session(store_path: &Path) -> bool {
    !store_path.join("antigravity-oauth-token").exists()
        && store_path
            .parent()
            .is_some_and(|dir| dir.join("antigravity-unified-session").is_file())
}

pub(crate) fn native(
    ctx: &Ctx,
    origin: &Origin,
    cwd: &str,
    current: Option<&Store>,
) -> Result<Vec<String>> {
    let saved = origin
        .store
        .as_ref()
        .context("source storage domain was not verified")?;
    let current = current.context("target storage domain is not accessible")?;
    if saved != current {
        bail!("storage domain or observed login changed");
    }
    match origin.kind.as_str() {
        "agy" => {
            if current.account.is_none() && !agy_unified_session(&current.path) {
                bail!("the current AGY login could not be compared with the saved login");
            }
            agy_summary(ctx, origin, cwd)?;
            let path = saved
                .path
                .join("conversations")
                .join(format!("{}.db", origin.id));
            if !path.is_file() {
                bail!("the AGY native trajectory database is unavailable");
            }
            let sql = format!(
                "SELECT cascade_id FROM trajectory_meta WHERE cascade_id = {}",
                sql_quote(&origin.id)
            );
            if !query(ctx, &path, &sql)?
                .iter()
                .any(|row| row["cascade_id"] == origin.id)
            {
                bail!("the AGY trajectory does not identify this conversation");
            }
            crate::agents::resume_args("agy", &origin.id).context("invalid AGY conversation ID")
        }
        "pi" => {
            let path = session_file(&saved.path, &origin.id, cwd, false)?;
            Ok(vec![
                "--session".into(),
                path.to_string_lossy().into_owned(),
            ])
        }
        "codex" => {
            if !crate::agents::is_uuid(&origin.id) {
                bail!("invalid Codex session ID");
            }
            session_file(&saved.path, &origin.id, cwd, true)?;
            crate::agents::resume_args("codex", &origin.id)
                .context("invalid Codex resume arguments")
        }
        _ => bail!(
            "native resume has no verified local reader for {}",
            origin.kind
        ),
    }
}

fn session_file(root: &Path, id: &str, cwd: &str, codex: bool) -> Result<PathBuf> {
    if id.is_empty() {
        bail!("no native session ID was reported");
    }
    let supplied = Path::new(id);
    let supplied_canonical = supplied.is_absolute().then(|| supplied.canonicalize().ok()).flatten();
    let underscore_suffix = format!("_{id}.jsonl");
    let dash_suffix = format!("-{id}.jsonl");
    let mut found = None;
    visit_session_files(root, codex, |path| {
        let matches_path = supplied.is_absolute()
            && (supplied == path
                || supplied_canonical
                    .as_ref()
                    .is_some_and(|canon| canon == &path || path.canonicalize().ok().as_ref() == Some(canon)));
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if !matches_path
            && !name.ends_with(&underscore_suffix)
            && !(codex && name.ends_with(&dash_suffix))
        {
            return Ok(());
        }
        let Some(header) = json_prefix(&path, SESSION_HEADER_BYTES, true) else {
            return Ok(());
        };
        if session_header_matches(&header, (!matches_path).then_some(id), cwd, codex)
            && found.replace(path).is_some()
        {
            bail!("more than one native session file matched the recorded ID");
        }
        Ok(())
    })?;
    found.context("no native session file matches the recorded ID and working directory")
}

const SESSION_HEADER_BYTES: u64 = 256 * 1024;

fn session_header_matches(header: &Value, id: Option<&str>, cwd: &str, codex: bool) -> bool {
    let (typ, data) = if codex { ("session_meta", &header["payload"]) } else { ("session", header) };
    header["type"] == typ
        && id.is_none_or(|id| data["id"] == id)
        && data["cwd"].as_str().is_some_and(|path| same_dir(Path::new(path), Path::new(cwd)))
}

fn visit_session_files(
    root: &Path,
    codex: bool,
    mut visit: impl FnMut(PathBuf) -> Result<()>,
) -> Result<()> {
    let mut folders = vec![(root.to_path_buf(), if codex { 3 } else { 0 })];
    while let Some((dir, depth)) = folders.pop() {
        for entry in fs::read_dir(dir)?.filter_map(|e| e.ok()) {
            let ty = entry.file_type()?;
            let path = entry.path();
            if ty.is_dir() && depth > 0 {
                folders.push((path, depth - 1));
            } else if ty.is_file() && path.extension().is_some_and(|ext| ext == "jsonl") {
                visit(path)?;
            }
        }
    }
    Ok(())
}

#[derive(Serialize)]
pub(crate) struct ReplyPreview {
    text: String,
    pub at: i64,
}

type SessionPaths = HashMap<String, Vec<PathBuf>>;

/// The date tree is scanned once per Codex store and overview invocation,
/// regardless of how many projects or lanes are visible.
#[derive(Default)]
pub(crate) struct ReplyPreviews {
    codex_paths: HashMap<PathBuf, Option<SessionPaths>>,
}

fn codex_session_paths(root: &Path) -> Result<SessionPaths> {
    let mut paths = SessionPaths::new();
    visit_session_files(root, true, |path| {
        let stem = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
        if let Some((prefix, id)) = stem.split_at_checked(stem.len().saturating_sub(36))
            && prefix.ends_with(['-', '_'])
            && crate::agents::is_uuid(id)
        {
            paths.entry(id.to_owned()).or_default().push(path);
        }
        Ok(())
    })?;
    Ok(paths)
}

impl ReplyPreviews {
    pub(crate) fn latest(
        &mut self,
        ctx: &Ctx,
        kind: &str,
        id: &str,
        cwd: &str,
        argv: &[String],
    ) -> Option<ReplyPreview> {
        let store = running_store(ctx, kind, cwd, argv)?;
        match kind {
            "agy" if crate::agents::is_agy_session_id(id) => {
                let origin = Origin {
                    kind: "agy".into(),
                    id: id.to_owned(),
                    store: Some(store.clone()),
                    ..Origin::default()
                };
                agy_summary(ctx, &origin, cwd).ok()?;
                let logs = store
                    .path
                    .join("brain")
                    .join(id)
                    .join(".system_generated/logs");
                ["transcript.jsonl", "transcript_full.jsonl"]
                    .into_iter()
                    .find_map(|name| {
                        let file = fs::File::open(logs.join(name)).ok()?;
                        if !file.metadata().ok()?.is_file() {
                            return None;
                        }
                        let bytes = reply_tail(file)?;
                        agy_reply(&bytes)
                    })
            }
            "codex" if crate::agents::is_uuid(id) => {
                let paths = self.codex_paths.entry(store.path)
                    .or_insert_with_key(|root| codex_session_paths(root).ok())
                    .as_ref()?.get(id)?;
                let mut matches = paths.iter().filter_map(|path| open_reply_session(path, Some(id), cwd, true));
                let file = matches.next()?;
                if matches.next().is_some() {
                    return None;
                }
                let bytes = reply_tail(file)?;
                codex_reply(&bytes, cwd)
            }
            "pi" => {
                if id.is_empty() || id.contains(['/', '\\']) || argv.iter().any(|arg| arg == "--no-session") {
                    return None;
                }
                latest_pi_reply(&store.path, id, cwd, argv)
            }
            _ => None,
        }
    }
}

fn latest_pi_reply(store_root: &Path, id: &str, cwd: &str, argv: &[String]) -> Option<ReplyPreview> {
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let _ = visit_session_files(store_root, false, |path| {
        if let Ok(meta) = fs::metadata(&path)
            && meta.is_file()
        {
            let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            candidates.push((modified, path));
        }
        Ok(())
    });
    // Check newest-modified session files first (ISO-timestamp filename as tie-breaker)
    // so an in-pane `/new` session supersedes a stale pre-`/new` `agent_session`.
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let mut newest: Option<(PathBuf, ReplyPreview)> = None;
    for (_, path) in candidates {
        let Some(file) = open_reply_session(&path, None, cwd, false) else {
            continue;
        };
        let Some(bytes) = reply_tail(file) else {
            continue;
        };
        if let Some(preview) = pi_reply(&bytes) {
            newest = Some((path, preview));
            break;
        }
    }

    // Also check the recorded session (when distinct from the newest file found
    // above) so touching an older session file cannot shadow a newer reply.
    let session = setting(argv, "--session");
    let selector = session
        .as_deref()
        .filter(|path| path.is_absolute())
        .and_then(Path::to_str)
        .unwrap_or(id);
    let recorded_path = session_file(store_root, selector, cwd, false)
        .or_else(|_| session_file(store_root, id, cwd, false))
        .ok();
    let recorded = recorded_path.and_then(|path| {
        if newest.as_ref().is_some_and(|(newest_path, _)| newest_path == &path) {
            return None;
        }
        let bytes = reply_tail(open_reply_session(&path, Some(id), cwd, false)?)?;
        pi_reply(&bytes)
    });

    match (newest.map(|(_, preview)| preview), recorded) {
        (Some(a), Some(b)) => Some(if a.at >= b.at { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn open_reply_session(path: &Path, id: Option<&str>, cwd: &str, codex: bool) -> Option<fs::File> {
    let file = fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let header = read_session_header(&file)?;
    session_header_matches(&header, id, cwd, codex).then_some(file)
}

fn read_session_header(file: &fs::File) -> Option<Value> {
    let mut header = Vec::new();
    BufReader::new(file.take(SESSION_HEADER_BYTES))
        .read_until(b'\n', &mut header)
        .ok()?;
    if !header.ends_with(b"\n") {
        return None;
    }
    serde_json::from_slice(&header).ok()
}

const REPLY_TAIL_BYTES: u64 = 2 * 1024 * 1024;
const REPLY_CHARS: usize = 120;

fn reply_tail(mut file: fs::File) -> Option<Vec<u8>> {
    let end = file.metadata().ok()?.len();
    let start = end.saturating_sub(REPLY_TAIL_BYTES);
    // Inspect the byte before the window to distinguish a whole first line
    // from the rest of a record whose beginning is outside the window.
    file.seek(SeekFrom::Start(start.saturating_sub(1))).ok()?;
    let mut bytes = Vec::new();
    file.take(end - start.saturating_sub(1)).read_to_end(&mut bytes).ok()?;
    let first = if start == 0 { 0 } else { bytes.iter().position(|&byte| byte == b'\n')? + 1 };
    let last = bytes.iter().rposition(|&byte| byte == b'\n')? + 1;
    bytes.truncate(last);
    bytes.drain(..first);
    Some(bytes)
}

fn reply_lines(bytes: &[u8]) -> impl DoubleEndedIterator<Item = &str> {
    bytes.split(|&byte| byte == b'\n').filter_map(|line| std::str::from_utf8(line).ok())
}

fn reply_preview_with_timestamp(timestamp: &str, text: &str) -> Option<ReplyPreview> {
    let at = timestamp.parse::<jiff::Timestamp>().ok()?.as_millisecond();
    let text = text
        .split(['\r', '\n', '\u{0085}', '\u{2028}', '\u{2029}'])
        .find_map(|line| {
            let line: String = line.chars()
                .map(|c| if c == '\t' { ' ' } else { c })
                .filter(|c| !c.is_control())
                .skip_while(|c| c.is_whitespace())
                .take(REPLY_CHARS + 1)
                .collect();
            if line.is_empty() {
                return None;
            }
            let text = if line.chars().count() > REPLY_CHARS {
                let prefix: String = line.chars().take(REPLY_CHARS - 1).collect();
                format!("{}…", prefix.trim_end())
            } else {
                line.trim_end().to_owned()
            };
            Some(text)
        })?;
    Some(ReplyPreview { text, at })
}

fn reply_preview(record: &Value, text: &str) -> Option<ReplyPreview> {
    reply_preview_with_timestamp(record["timestamp"].as_str()?, text)
}

fn agy_reply(bytes: &[u8]) -> Option<ReplyPreview> {
    reply_lines(bytes).rev().find_map(|line| {
        if !line.contains("\"PLANNER_RESPONSE\"") {
            return None;
        }
        let record = serde_json::from_str::<Value>(line).ok()?;
        if record["type"] != "PLANNER_RESPONSE" || record["status"] != "DONE" {
            return None;
        }
        if record
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty())
        {
            return None;
        }
        let text = extract_content_blocks(&record["content"], &["text", "output_text"]);
        let timestamp = record["created_at"]
            .as_str()
            .or_else(|| record["timestamp"].as_str())?;
        reply_preview_with_timestamp(timestamp, &text)
    })
}

fn codex_reply(bytes: &[u8], cwd: &str) -> Option<ReplyPreview> {
    let mut contexts = HashMap::new();
    let mut latest = None;
    for line in reply_lines(bytes) {
        if !line.contains("\"turn_context\"") && !line.contains("\"task_complete\"") {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let payload = &record["payload"];
        let Some(turn) = payload["turn_id"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        if record["type"] == "turn_context" {
            let same_workspace = payload["cwd"].as_str()
                .is_some_and(|path| same_dir(Path::new(path), Path::new(cwd)));
            contexts.insert(turn.to_owned(), same_workspace);
        } else if record["type"] == "event_msg"
            && payload["type"] == "task_complete"
            && contexts.get(turn).copied().unwrap_or(true)
            && let Some(text) = payload["last_agent_message"].as_str()
            && let Some(preview) = reply_preview(&record, text)
        {
            latest = Some(preview);
        }
    }
    latest
}

fn pi_reply(bytes: &[u8]) -> Option<ReplyPreview> {
    reply_lines(bytes).rev().find_map(|line| {
        if !line.contains("\"stopReason\"") {
            return None;
        }
        let record = serde_json::from_str::<Value>(line).ok()?;
        let message = &record["message"];
        if record["type"] != "message" || message["role"] != "assistant" || message["stopReason"] != "stop" {
            return None;
        }
        message["content"].as_array()?.iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .find_map(|text| reply_preview(&record, text))
    })
}

fn stderr_snippet(stderr: &str) -> String {
    const MAX_CHARS: usize = 200;
    let clean: String = stderr
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > MAX_CHARS {
        let prefix: String = collapsed.chars().take(MAX_CHARS - 1).collect();
        format!("{}…", prefix.trim_end())
    } else {
        collapsed
    }
}

fn query(ctx: &Ctx, db: &Path, sql: &str) -> Result<Vec<Value>> {
    if !db.is_file() {
        bail!("local AGY database is missing");
    }
    let read = |location: &str| {
        let cmd = Cmd::new("sqlite3", Duration::from_secs(4)).args([
            "-batch",
            "-bail",
            "-readonly",
            "-json",
            "-cmd",
            ".timeout 2000",
            location,
            sql,
        ]);
        ctx.runner
            .run(&cmd)
            .context("cannot run the local SQLite reader")
    };
    let mut out = read(&db.to_string_lossy())?;
    // The macOS reader can refuse a checkpointed WAL database whose -shm
    // was removed on last close. Immutable mode opens the main file alone.
    // Use it only while the main file is stable and there are no WAL frames
    // to lose. An active WAL must be read through ordinary SQLite locking.
    if !out.success()
        && (out.stderr.contains("unable to open database file")
            || out.stderr.contains("readonly database"))
        && let Some(before) = checkpointed(db)
    {
        out = read(&immutable_uri(db))?;
        if checkpointed(db) != Some(before) {
            bail!("the AGY database changed during the checkpointed read");
        }
    }
    if !out.success() {
        let detail = stderr_snippet(&out.stderr);
        if detail.is_empty() {
            bail!("the local AGY SQLite reader could not read this schema or database");
        }
        bail!("the local AGY SQLite reader could not read this schema or database: {detail}");
    }
    if out.stdout.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&out.stdout).context("the SQLite reader returned an unexpected format")
}

fn checkpointed(db: &Path) -> Option<(u64, u64, u64, std::time::SystemTime)> {
    let mut wal = db.as_os_str().to_os_string();
    wal.push("-wal");
    match fs::metadata(wal) {
        Ok(meta) if meta.is_file() && meta.len() == 0 => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return None,
    }
    let meta = fs::metadata(db).ok()?;
    Some((meta.dev(), meta.ino(), meta.len(), meta.modified().ok()?))
}

fn immutable_uri(db: &Path) -> String {
    let mut uri = String::from("file:");
    for &byte in db.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    uri
}

pub(crate) fn same_dir(a: &Path, b: &Path) -> bool {
    a.is_absolute()
        && b.is_absolute()
        && (a == b
            || a.canonicalize()
                .ok()
                .is_some_and(|p| b.canonicalize().ok() == Some(p)))
}

fn file_uri(uri: &str) -> Option<PathBuf> {
    let mut rest = uri.strip_prefix("file://")?.as_bytes().iter().copied();
    let mut bytes = Vec::new();
    while let Some(b) = rest.next() {
        if b == b'%' {
            let hi = (rest.next()? as char).to_digit(16)?;
            let lo = (rest.next()? as char).to_digit(16)?;
            bytes.push((hi * 16 + lo) as u8);
        } else {
            bytes.push(b);
        }
    }
    let path = PathBuf::from(String::from_utf8(bytes).ok()?);
    path.is_absolute().then_some(path)
}

fn sql_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn agy_summary(ctx: &Ctx, origin: &Origin, cwd: &str) -> Result<(PathBuf, Vec<String>)> {
    if !crate::agents::is_agy_session_id(&origin.id) {
        bail!("AGY did not report a valid conversation ID");
    }
    let store = origin
        .store
        .as_ref()
        .context("the AGY local storage domain is unavailable")?;
    let db = store.path.join("conversation_summaries.db");
    let sql = format!(
        "SELECT workspace_uris FROM conversation_summaries WHERE conversation_id = {} AND app_data_dir = 'antigravity-cli'",
        sql_quote(&origin.id)
    );
    let summaries = query(ctx, &db, &sql)?;
    let uris: Vec<String> = serde_json::from_str(
        summaries
            .first()
            .and_then(|r| r["workspace_uris"].as_str())
            .context("the conversation is absent from the local AGY CLI index")?,
    )?;
    if !uris
        .iter()
        .filter_map(|uri| file_uri(uri))
        .any(|p| same_dir(&p, Path::new(cwd)))
    {
        bail!("the indexed AGY workspace does not match this pane's working directory");
    }
    Ok((db, uris))
}

fn verified_agy_store(ctx: &Ctx, origin: &Origin, cwd: &str) -> Result<PathBuf> {
    let saved = origin
        .store
        .as_ref()
        .context("the AGY local storage domain is unavailable")?;
    if saved.account.is_none() && !agy_unified_session(&saved.path) {
        bail!("the saved AGY login could not be verified");
    }
    if store(ctx, "agy", cwd, &[]).as_ref() != Some(saved) {
        bail!("the AGY storage domain or observed login changed");
    }
    let (db, uris) = agy_summary(ctx, origin, cwd)?;
    if !uris
        .iter()
        .all(|uri| file_uri(uri).is_some_and(|p| same_dir(&p, Path::new(cwd))))
    {
        bail!("the AGY conversation is associated with additional workspaces");
    }
    Ok(db)
}

/// Reconstruct visible steps in order before filtering user inputs and replies.
fn agy_index_excerpt(ctx: &Ctx, db: &Path, origin: &Origin, brief: Option<&str>) -> Result<String> {
    let sql = format!(
        "SELECT CASE WHEN size <= 262144 THEN user_body END AS user_body, \
         CASE WHEN size <= 262144 THEN agent_body END AS agent_body, \
         CASE WHEN size <= 262144 THEN CAST(user_step_byte_offsets AS TEXT) END AS user_offsets, \
         CASE WHEN size <= 262144 THEN CAST(agent_step_byte_offsets AS TEXT) END AS agent_offsets, \
         size > 262144 AS oversized \
         FROM (SELECT *, COALESCE(length(CAST(user_body AS BLOB)), 0) \
         + COALESCE(length(CAST(agent_body AS BLOB)), 0) AS size \
         FROM conversations_fts WHERE conversation_id = {} AND archived = 0 AND chunk_index >= 0 \
         ORDER BY chunk_index DESC LIMIT 2) ORDER BY chunk_index DESC",
        sql_quote(&origin.id)
    );
    let mut turns = TurnCollector::new();
    turns.skip_assistant_reply = true; // The first indexed chunk can start mid-reply.
    for row in query(ctx, db, &sql)?.iter().rev() {
        if row["oversized"] == 1 {
            bail!("an AGY index chunk is too large to filter safely");
        }
        let mut steps = Vec::new();
        for (role, body, offsets) in [
            ("user", "user_body", "user_offsets"),
            ("assistant", "agent_body", "agent_offsets"),
        ] {
            let text = row[body].as_str().unwrap_or("");
            if text.is_empty() && row[offsets].is_null() {
                continue;
            }
            let offsets: Vec<(usize, usize)> = serde_json::from_str(
                row[offsets]
                    .as_str()
                    .context("AGY index is missing step offsets")?,
            )?;
            if offsets.first().map(|(_, start)| *start).unwrap_or(text.len()) != 0 {
                bail!("AGY index step offsets do not cover the body");
            }
            for (i, &(step, start)) in offsets.iter().enumerate() {
                let end = offsets.get(i + 1).map_or(text.len(), |(_, next)| *next);
                let part = text.get(start..end).context("invalid AGY index step range")?;
                steps.push((step, role, part));
            }
        }
        steps.sort_unstable_by_key(|(step, _, _)| *step);
        if steps.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            bail!("AGY index assigns multiple messages to the same step");
        }
        for (_, role, text) in steps {
            push_agy_step(&mut turns, role, text, brief);
        }
    }
    turns.finish()
}

const MAX_EXCERPT_TURNS: usize = 8;
const MAX_EXCERPT_CHARS: usize = 5000;
const MAX_TURN_CHARS: usize = 1500;

fn is_automated_user_message(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("[hp inbox]")
        || trimmed.starts_with("[hp ticker]")
        || trimmed.starts_with("[hp ticker:")
        || trimmed.starts_with("This session was opened by the user\u{2019}s profile switch.")
        || trimmed.starts_with("This session was opened by the user's profile switch.")
}

fn sanitize_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

fn bound_text(text: &str, max_chars: usize) -> String {
    let clean = sanitize_text(text);
    let trimmed = clean.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let head = max_chars / 3;
    let tail = max_chars.saturating_sub(head + 7);
    let prefix: String = trimmed.chars().take(head).collect();
    let suffix: String = trimmed.chars().skip(count.saturating_sub(tail)).collect();
    format!("{prefix}\n[...]\n{suffix}")
}

struct TurnCollector {
    turns: VecDeque<(&'static str, String)>,
    saw_any: bool,
    skip_assistant_reply: bool,
}

impl TurnCollector {
    fn new() -> Self {
        Self {
            turns: VecDeque::with_capacity(MAX_EXCERPT_TURNS),
            saw_any: false,
            skip_assistant_reply: false,
        }
    }

    fn push(&mut self, role: &'static str, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        self.saw_any = true;
        if role == "user" {
            if is_automated_user_message(trimmed) {
                self.skip_assistant_reply = true;
                return;
            }
            self.skip_assistant_reply = false;
        } else if self.skip_assistant_reply {
            return;
        }
        let bounded = bound_text(trimmed, MAX_TURN_CHARS);
        if bounded.is_empty() {
            return;
        }
        if self
            .turns
            .back()
            .is_some_and(|(prev_role, prev_text)| *prev_role == role && prev_text == &bounded)
        {
            return;
        }
        if self.turns.len() == MAX_EXCERPT_TURNS {
            self.turns.pop_front();
        }
        self.turns.push_back((role, bounded));
    }

    fn finish(self) -> Result<String> {
        if !self.saw_any {
            bail!("source transcript contains no readable user or assistant turns");
        }
        if self.turns.is_empty() {
            return Ok(String::new());
        }
        format_turns(self.turns)
    }
}

fn format_turns(turns: VecDeque<(&'static str, String)>) -> Result<String> {
    if turns.is_empty() {
        return Ok(String::new());
    }
    let mut chosen = Vec::new();
    let mut used = 0usize;
    for (role, text) in turns.into_iter().rev() {
        let len = text.chars().count();
        if !chosen.is_empty() && used + len > MAX_EXCERPT_CHARS {
            break;
        }
        let text = if chosen.is_empty() && len > MAX_EXCERPT_CHARS {
            bound_text(&text, MAX_EXCERPT_CHARS)
        } else {
            text
        };
        used += text.chars().count();
        chosen.push((role, text));
    }
    chosen.reverse();
    let mut excerpt = String::new();
    for (role, text) in chosen {
        excerpt.push_str(&format!("{role} excerpt: {}\n", serde_json::to_string(&text)?));
    }
    Ok(excerpt)
}

fn extract_content_blocks(value: &Value, allowed_types: &[&str]) -> String {
    if let Some(s) = value.as_str() {
        return s.to_string();
    }
    let Some(items) = value.as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for item in items {
        let typ = item["type"].as_str().unwrap_or("");
        if allowed_types.contains(&typ)
            && let Some(text) = item["text"].as_str()
            && !text.trim().is_empty()
        {
            parts.push(text.trim());
        }
    }
    parts.join("\n")
}

const EXCERPT_TAIL_BYTES: u64 = 4 * 1024 * 1024;

fn excerpt_tail(mut file: fs::File) -> Result<Vec<u8>> {
    let end = file.metadata()?.len();
    let start = end.saturating_sub(EXCERPT_TAIL_BYTES);
    file.seek(SeekFrom::Start(start.saturating_sub(1)))?;
    let mut bytes = Vec::new();
    file.take(end - start.saturating_sub(1))
        .read_to_end(&mut bytes)?;
    if start > 0 {
        if let Some(pos) = bytes.iter().position(|&b| b == b'\n') {
            bytes.drain(..pos + 1);
        } else {
            bytes.clear();
        }
    }
    Ok(bytes)
}

fn pi_excerpt(ctx: &Ctx, origin: &Origin, cwd: &str) -> Result<String> {
    let root = origin
        .store
        .as_ref()
        .map(|s| s.path.clone())
        .or_else(|| store(ctx, "pi", cwd, &[]).map(|s| s.path))
        .context("the Pi session storage directory is unavailable")?;
    let path = session_file(&root, &origin.id, cwd, false)?;
    let bytes = excerpt_tail(fs::File::open(&path).context("could not open Pi session file")?)?;
    let mut turns = TurnCollector::new();
    for line in reply_lines(&bytes) {
        if line.trim().is_empty()
            || !line.contains("\"message\"")
            || (!line.contains("\"user\"") && !line.contains("\"assistant\""))
        {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val["type"] != "message" {
            continue;
        }
        let msg = &val["message"];
        let role = match msg["role"].as_str() {
            Some("user") => "user",
            Some("assistant") => "assistant",
            _ => continue,
        };
        let text = extract_content_blocks(&msg["content"], &["text"]);
        turns.push(role, &text);
    }
    turns.finish()
}

fn codex_excerpt(ctx: &Ctx, origin: &Origin, cwd: &str) -> Result<String> {
    let root = origin
        .store
        .as_ref()
        .map(|s| s.path.clone())
        .or_else(|| store(ctx, "codex", cwd, &[]).map(|s| s.path))
        .context("the Codex session storage directory is unavailable")?;
    let path = session_file(&root, &origin.id, cwd, true)?;
    let bytes = excerpt_tail(fs::File::open(&path).context("could not open Codex session file")?)?;
    let mut turns = TurnCollector::new();
    for line in reply_lines(&bytes) {
        if line.trim().is_empty()
            || !line.contains("\"response_item\"")
            || (!line.contains("\"user\"") && !line.contains("\"assistant\""))
        {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val["type"] != "response_item" {
            continue;
        }
        let payload = &val["payload"];
        let role = match payload["role"].as_str() {
            Some("user") => "user",
            Some("assistant") => "assistant",
            _ => continue,
        };
        let text = extract_content_blocks(&payload["content"], &["input_text", "output_text", "text"]);
        let trimmed = text.trim();
        if role == "user"
            && (trimmed.starts_with("# AGENTS.md instructions")
                || trimmed.starts_with("<environment_context>")
                || trimmed.starts_with("<permissions instructions>"))
        {
            continue;
        }
        turns.push(role, trimmed);
    }
    turns.finish()
}

fn strip_agy_user_wrapper(content: &str) -> &str {
    let text = content.trim();
    if let Some(wrapped) = text.strip_prefix("<USER_REQUEST>") {
        return wrapped.split_once("</USER_REQUEST>").map_or("", |(inner, _)| inner.trim());
    }
    text
}

fn push_agy_step(turns: &mut TurnCollector, role: &'static str, text: &str, brief: Option<&str>) {
    let text = if role == "user" {
        strip_agy_user_wrapper(text)
    } else {
        text
    };
    if role == "user" && brief == Some(text) {
        // The destination already reads the brief, but replies may contain
        // actual work performed after launch.
        turns.saw_any = true;
        turns.skip_assistant_reply = false;
    } else if role == "user" && text.is_empty() {
        turns.skip_assistant_reply = true;
    } else {
        turns.push(role, text);
    }
}

fn agy_transcript_excerpt(path: &Path, brief: Option<&str>) -> Result<String> {
    let bytes = excerpt_tail(fs::File::open(path).context("could not open AGY transcript")?)?;
    let mut turns = TurnCollector::new();
    turns.skip_assistant_reply = true;
    for raw in bytes.split(|&byte| byte == b'\n') {
        let line = std::str::from_utf8(raw).context("could not read an AGY transcript line")?;
        if line.trim().is_empty()
            || (!line.contains("\"USER_INPUT\"") && !line.contains("\"PLANNER_RESPONSE\""))
        {
            continue;
        }
        let val: Value = serde_json::from_str(line).context("invalid AGY transcript line")?;
        match val["type"].as_str() {
            Some("USER_INPUT") => {
                let text = extract_content_blocks(&val["content"], &["text", "input_text"]);
                push_agy_step(&mut turns, "user", &text, brief);
            }
            Some("PLANNER_RESPONSE") => {
                // Visible assistant replies in AGY transcript.jsonl live in `content`
                // (separate from `thinking` and `tool_calls`).
                let text = extract_content_blocks(&val["content"], &["text", "output_text"]);
                turns.push("assistant", &text);
            }
            _ => {}
        }
    }
    turns.finish()
}

/// Extract bounded recent user/assistant conversation turns from local
/// transcripts for any supported source harness (`pi`, `codex`, `agy`).
pub(crate) fn extract_excerpt(
    ctx: &Ctx,
    origin: &Origin,
    cwd: &str,
    brief: Option<&str>,
) -> Result<String> {
    match origin.kind.as_str() {
        "pi" => pi_excerpt(ctx, origin, cwd),
        "codex" => codex_excerpt(ctx, origin, cwd),
        "agy" => {
            if !crate::agents::is_agy_session_id(&origin.id) {
                bail!("AGY did not report a valid conversation ID");
            }
            let db = verified_agy_store(ctx, origin, cwd)?;
            let logs = db
                .parent()
                .context("invalid AGY store path")?
                .join("brain")
                .join(&origin.id)
                .join(".system_generated/logs");
            agy_transcript_excerpt(&logs.join("transcript_full.jsonl"), brief)
                .or_else(|_| agy_transcript_excerpt(&logs.join("transcript.jsonl"), brief))
                .or_else(|transcript| {
                    agy_index_excerpt(ctx, &db, origin, brief).with_context(|| {
                        format!("AGY transcript could not be read ({transcript:#}); index fallback failed")
                    })
                })
        }
        other => bail!("no local transcript reader for source harness `{other}`"),
    }
}

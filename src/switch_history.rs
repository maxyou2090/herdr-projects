//! Local session evidence for profile switching. The AGY search index exports
//! text only. Its native trajectory and Pi's native JSONL remain with their CLIs.
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

pub(crate) fn running_store(ctx: &Ctx, kind: &str, cwd: &str, argv: &[String]) -> Option<Store> {
    if kind == "agy" {
        return store(ctx, kind, cwd, &[]);
    }
    let is_executable =
        |arg: &str, name: &str| Path::new(arg).file_name().is_some_and(|part| part == name);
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
            if current.account.is_none() {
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
    let mut folders = vec![(root.to_path_buf(), if codex { 3 } else { 0 })];
    let mut found = None;
    while let Some((dir, depth)) = folders.pop() {
        for entry in fs::read_dir(dir)?.filter_map(|e| e.ok()) {
            let ty = entry.file_type()?;
            let path = entry.path();
            if ty.is_dir() && depth > 0 {
                folders.push((path, depth - 1));
            } else if ty.is_file() && path.extension().is_some_and(|ext| ext == "jsonl") {
                let matches_path = supplied.is_absolute() && supplied == path;
                if !matches_path
                    && !entry
                        .file_name()
                        .to_string_lossy()
                        .ends_with(&format!("_{id}.jsonl"))
                    && !(codex
                        && entry
                            .file_name()
                            .to_string_lossy()
                            .ends_with(&format!("-{id}.jsonl")))
                {
                    continue;
                }
                let Some(header) = json_prefix(&path, 256 * 1024, true) else {
                    continue;
                };
                let data = if codex { &header["payload"] } else { &header };
                let typ = if codex { "session_meta" } else { "session" };
                if header["type"] != typ
                    || (!matches_path && data["id"] != id)
                    || !data["cwd"]
                        .as_str()
                        .is_some_and(|p| same_dir(Path::new(p), Path::new(cwd)))
                {
                    continue;
                }
                if found.replace(path).is_some() {
                    bail!("more than one native session file matched the recorded ID");
                }
            }
        }
    }
    found.context("no native session file matches the recorded ID and working directory")
}

fn query(ctx: &Ctx, db: &Path, sql: &str) -> Result<Vec<Value>> {
    if !db.is_file() {
        bail!("local AGY database is missing");
    }
    let read = |location: &str| {
        let cmd = Cmd::new("sqlite3", Duration::from_secs(3)).args([
            "-batch",
            "-bail",
            "-readonly",
            "-json",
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
        && out.stderr.contains("unable to open database file")
        && let Some(before) = checkpointed(db)
    {
        out = read(&immutable_uri(db))?;
        if checkpointed(db) != Some(before) {
            bail!("the AGY database changed during the checkpointed read");
        }
    }
    if !out.success() {
        bail!("the local AGY SQLite reader could not read this schema or database");
    }
    if out.stdout.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&out.stdout).context("the SQLite reader returned an unexpected format")
}

fn checkpointed(db: &Path) -> Option<(u64, std::time::SystemTime)> {
    let mut wal = db.as_os_str().to_os_string();
    wal.push("-wal");
    match fs::metadata(wal) {
        Ok(meta) if meta.is_file() && meta.len() == 0 => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return None,
    }
    let meta = fs::metadata(db).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

fn immutable_uri(db: &Path) -> String {
    let mut uri = String::from("file:");
    for byte in db.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    uri
}

fn same_dir(a: &Path, b: &Path) -> bool {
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

/// Read a bounded excerpt from the index, without trajectory blobs, tool
/// results, system messages, credentials or neighboring conversations.
pub(crate) fn agy_excerpt(ctx: &Ctx, origin: &Origin, cwd: &str) -> Result<String> {
    let (db, uris) = agy_summary(ctx, origin, cwd)?;
    if !uris
        .iter()
        .all(|uri| file_uri(uri).is_some_and(|p| same_dir(&p, Path::new(cwd))))
    {
        bail!("the AGY conversation is associated with additional workspaces");
    }
    if store(ctx, "agy", cwd, &[]).as_ref() != origin.store.as_ref() {
        bail!("the AGY storage domain or observed login changed");
    }
    let sql = format!(
        "SELECT substr(user_body, -1000) AS user_text, substr(agent_body, -1400) AS assistant_text \
         FROM conversations_fts WHERE conversation_id = {} AND archived = 0 AND chunk_index >= 0 \
         ORDER BY chunk_index DESC LIMIT 2",
        sql_quote(&origin.id)
    );
    let mut turns = TurnCollector::new();
    for row in query(ctx, &db, &sql)?.iter().rev() {
        for (role, field) in [("user", "user_text"), ("assistant", "assistant_text")] {
            if let Some(text) = row[field].as_str() {
                turns.push(role, text);
            }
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

fn pi_excerpt(ctx: &Ctx, origin: &Origin, cwd: &str) -> Result<String> {
    let root = origin
        .store
        .as_ref()
        .map(|s| s.path.clone())
        .or_else(|| store(ctx, "pi", cwd, &[]).map(|s| s.path))
        .context("the Pi session storage directory is unavailable")?;
    let path = session_file(&root, &origin.id, cwd, false)?;
    let reader = BufReader::new(fs::File::open(&path).context("could not open Pi session file")?);
    let mut turns = TurnCollector::new();
    for line in reader.lines() {
        let Ok(line) = line else {
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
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
    let reader =
        BufReader::new(fs::File::open(&path).context("could not open Codex session file")?);
    let mut turns = TurnCollector::new();
    for line in reader.lines() {
        let Ok(line) = line else {
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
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

fn agy_transcript_excerpt(ctx: &Ctx, origin: &Origin, cwd: &str) -> Result<String> {
    if !crate::agents::is_agy_session_id(&origin.id) {
        bail!("AGY did not report a valid conversation ID");
    }
    let root = origin
        .store
        .as_ref()
        .map(|s| s.path.clone())
        .or_else(|| store(ctx, "agy", cwd, &[]).map(|s| s.path))
        .context("the AGY local storage domain is unavailable")?;
    let path = root
        .join("brain")
        .join(&origin.id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    if !path.is_file() {
        bail!("local AGY transcript.jsonl is unavailable");
    }
    let reader =
        BufReader::new(fs::File::open(&path).context("could not open AGY transcript.jsonl")?);
    let mut turns = TurnCollector::new();
    for line in reader.lines() {
        let Ok(line) = line else {
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match val["type"].as_str() {
            Some("USER_INPUT") => {
                if let Some(content) = val["content"].as_str() {
                    turns.push("user", strip_agy_user_wrapper(content));
                }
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
pub(crate) fn extract_excerpt(ctx: &Ctx, origin: &Origin, cwd: &str) -> Result<String> {
    match origin.kind.as_str() {
        "pi" => pi_excerpt(ctx, origin, cwd),
        "codex" => codex_excerpt(ctx, origin, cwd),
        "agy" => agy_transcript_excerpt(ctx, origin, cwd).or_else(|transcript| {
            agy_excerpt(ctx, origin, cwd)
                .with_context(|| format!("AGY transcript could not be read ({transcript:#}); index fallback failed"))
        }),
        other => bail!("no local transcript reader for source harness `{other}`"),
    }
}

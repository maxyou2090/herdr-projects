//! Local session evidence for profile switching. The AGY search index exports
//! text only. Its native trajectory and Pi's native JSONL remain with their CLIs.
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
                "SELECT cascade_id FROM trajectory_meta WHERE cascade_id = '{}'",
                origin.id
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
        "SELECT workspace_uris FROM conversation_summaries WHERE conversation_id = '{}' AND app_data_dir = 'antigravity-cli'",
        origin.id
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
         FROM conversations_fts WHERE conversation_id = '{}' AND archived = 0 AND chunk_index >= 0 \
         ORDER BY chunk_index DESC LIMIT 2",
        origin.id
    );
    let mut excerpt = String::new();
    for row in query(ctx, &db, &sql)?.iter().rev() {
        for (label, field) in [
            ("user excerpt", "user_text"),
            ("assistant excerpt", "assistant_text"),
        ] {
            if let Some(text) = row[field].as_str().filter(|s| !s.trim().is_empty()) {
                let text: String = text
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
                    .collect();
                excerpt.push_str(&format!("{label}: {}\n", serde_json::to_string(&text)?));
            }
        }
    }
    if excerpt.is_empty() {
        bail!("the AGY index contains no readable user or assistant excerpt");
    }
    Ok(excerpt)
}

//! `set`, `routine toggle` and `open-file`: the small edits a person makes by
//! hand, each a CLI command. Front matter is edited with toml_edit, so the
//! rest of the file keeps its formatting.

use std::path::Path;

use anyhow::{Context, Result, bail};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table};

use crate::paths::Ctx;
use crate::project::{self, Project, Settings};

/// The keys `set` accepts, with what they hold.
pub const KEYS: [(&str, &str); 11] = [
    ("name", "text"),
    ("coordinator_profile", "profile name"),
    ("thread_profile", "profile name"),
    ("auto_resolve_days", "number (0 = never)"),
    ("auto_resolve_nopr", "15m, 30m or off"),
    ("nudge", "true/false"),
    ("auto_resume_network", "true/false"),
    ("coordinator_turn_limit", "10m, 5m or off"),
    ("base", "git ref a worktree thread starts from"),
    ("repos.add", "PATH"),
    ("repos.remove", "PATH"),
];

/// Splits `+++` front matter from the rest, keeping both verbatim.
fn split(text: &str) -> Result<(&str, &str)> {
    let rest = text.strip_prefix("+++\n").context("the file must start with a `+++` line")?;
    match rest.find("\n+++\n") {
        Some(end) => Ok((&rest[..end + 1], &rest[end + 5..])),
        None => rest.strip_suffix("\n+++").map(|f| (f, "")).context("no closing `+++` line"),
    }
}

fn join(front: &str, body: &str) -> String {
    let front = front.trim_end_matches('\n');
    if body.is_empty() { format!("+++\n{front}\n+++\n") } else { format!("+++\n{front}\n+++\n{body}") }
}

fn parse_bool(value: &str) -> Result<bool> {
    match value {
        "true" | "on" | "yes" => Ok(true),
        "false" | "off" | "no" => Ok(false),
        other => bail!("`{other}` is not true or false"),
    }
}

/// `new` writes `repos = []` (or inline tables): turn it into `[[repos]]`
/// tables so entries can be added and removed.
fn normalize_repos(doc: &mut DocumentMut) -> Result<()> {
    let tables = match doc.get("repos") {
        None => Some(ArrayOfTables::new()),
        Some(Item::ArrayOfTables(_)) => None,
        Some(Item::Value(toml_edit::Value::Array(array))) => {
            let mut tables = ArrayOfTables::new();
            for value in array.iter() {
                let inline = value.as_inline_table().context("`repos` entries must be tables")?;
                tables.push(inline.clone().into_table());
            }
            Some(tables)
        }
        Some(_) => bail!("`repos` must be a list of tables"),
    };
    if let Some(tables) = tables {
        // Array-of-tables must come after the plain keys: re-insert at the end.
        doc.remove("repos");
        doc["repos"] = Item::ArrayOfTables(tables);
    }
    Ok(())
}

/// Applies one setting to PROJECT.md's text, validating the result.
pub fn set_in(text: &str, key: &str, value: &str) -> Result<String> {
    let (front, body) = split(text)?;
    let mut doc = front.parse::<DocumentMut>().context("PROJECT.md front matter does not parse")?;
    let value = value.trim();
    match key {
        "name" => {
            if value.is_empty() {
                bail!("the name may not be empty");
            }
            doc[key] = toml_edit::value(value);
        }
        "coordinator_profile" | "thread_profile" | "coordinator_agent" | "thread_agent" => {
            crate::profiles::validate_name(value)?;
            // The old key names the same setting: keep one of them.
            let role = key.split('_').next().unwrap_or_default();
            doc.remove(&format!("{role}_agent"));
            doc[&format!("{role}_profile")] = toml_edit::value(value);
        }
        "auto_resolve_days" => {
            let n: i64 = value.parse().ok().filter(|n: &i64| *n >= 0 && *n <= 1000).with_context(|| format!("`{value}` is not a number from 0 to 1000"))?;
            doc[key] = toml_edit::value(n);
        }
        "nudge" | "auto_resume_network" => doc[key] = toml_edit::value(parse_bool(value)?),
        "auto_resolve_nopr" => {
            let window = crate::project::NoprWindow::parse(value).map_err(|why| anyhow::anyhow!(why))?;
            doc[key] = toml_edit::value(window.text());
        }
        "coordinator_turn_limit" => {
            let limit = crate::project::TurnLimit::parse(value).map_err(|why| anyhow::anyhow!(why))?;
            doc[key] = toml_edit::value(limit.text());
        }
        // The ref a new worktree thread starts from. A value with whitespace in
        // it is not a ref, and an empty one is not "unset": the line is what
        // makes the project name a base at all, so removing it is a hand edit.
        "base" => {
            if value.is_empty() {
                bail!("give a ref such as origin/main or port/herdr-core; to go back to the remote's default branch, remove the line from PROJECT.md");
            }
            if value.chars().any(char::is_whitespace) {
                bail!("`{value}` has whitespace in it; a git ref does not");
            }
            doc[key] = toml_edit::value(value);
        }
        "repos.add" => {
            if value.is_empty() {
                bail!("give a repository path");
            }
            let path = std::fs::canonicalize(value).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| value.to_string());
            normalize_repos(&mut doc)?;
            let repos = doc["repos"].as_array_of_tables_mut().context("`repos` must be [[repos]] tables")?;
            if repos.iter().any(|t| t.get("path").and_then(Item::as_str) == Some(path.as_str())) {
                bail!("{value} is already listed");
            }
            let mut table = Table::new();
            table["path"] = toml_edit::value(path);
            repos.push(table);
        }
        "repos.remove" => {
            normalize_repos(&mut doc)?;
            let repos = doc.get_mut("repos").and_then(Item::as_array_of_tables_mut).context("no repos are listed")?;
            let before = repos.len();
            let canonical = std::fs::canonicalize(value).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| value.to_string());
            repos.retain(|t| {
                let path = t.get("path").and_then(Item::as_str).unwrap_or("");
                !(path == value || path == canonical)
            });
            if repos.len() == before {
                bail!("{value} is not listed");
            }
        }
        other => bail!("unknown setting `{other}`; one of: {}", KEYS.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(", ")),
    }
    let front = doc.to_string();
    // The result must still be the settings the binary reads.
    toml::from_str::<Settings>(&front).context("the edited settings do not parse")?;
    Ok(join(&front, body))
}

/// `set <slug> <key> <value>`.
pub fn set(ctx: &Ctx, slug: &str, key: &str, value: &str) -> Result<()> {
    let project = Project::load(&ctx.root, slug)?;
    if let Some(role) = key.strip_suffix("_profile").or(key.strip_suffix("_agent")) {
        // A default must be a profile this project may use.
        let role = crate::profiles::Role::parse(role)?;
        let config = crate::profiles::load(&ctx.config_dir)?;
        config.get(value.trim()).with_context(|| format!("there is no profile `{}`; `profile list` shows them", value.trim()))?;
        crate::profiles::check_allowed(&config, &project.safety(&ctx.config_dir)?, role, value.trim(), slug)?;
    }
    {
        let _lock = project.lock()?;
        let text = std::fs::read_to_string(project.project_md())?;
        let edited = set_in(&text, key, value)?;
        project::write_atomic(&project.project_md(), edited.as_bytes())?;
    }
    if key == "name" {
        // The priming file names the project.
        let _ = project::write_priming(&project, &crate::coordinator::current_prefix(&ctx.root)?, "set");
    }
    println!("{slug}: {key} = {value}");
    Ok(())
}

/// Sets `enabled` in `routines/<name>.md` (or flips it when `to` is `None`),
/// validates the edited routine, writes it atomically under `project.lock()`,
/// and appends to `.state/routine-journal.log`. Returns the resulting `enabled`
/// value.
pub fn set_routine_enabled(project: &Project, name: &str, to: Option<bool>, action: &str, source: &str) -> Result<bool> {
    project::validate_slug(name)?;
    let path = project.dir().join("routines").join(format!("{name}.md"));
    let _lock = project.lock()?;
    let text = std::fs::read_to_string(&path).with_context(|| format!("no routine `{name}` in `{}`", project.slug))?;
    let (front, body) = split(&text)?;
    let mut doc = front.parse::<DocumentMut>().context("the routine's front matter does not parse")?;
    let current = doc.get("enabled").and_then(Item::as_bool).unwrap_or(true);
    let enabled = to.unwrap_or(!current);
    doc["enabled"] = toml_edit::value(enabled);
    let edited = join(&doc.to_string(), body);
    crate::routine::parse(name, &edited)?;
    project::write_atomic(&path, edited.as_bytes())?;
    // Best effort: a routine that toggled stays toggled even if the record
    // cannot be written.
    crate::routine::journal_locked_or_warn(project, action, name, if enabled { "enabled" } else { "disabled" }, source);
    Ok(enabled)
}

/// `routine toggle <slug> <name> [--on|--off]`: flips `enabled` and records
/// who did it in `.state/routine-journal.log`.
pub fn routine_toggle(ctx: &Ctx, slug: &str, name: &str, to: Option<bool>) -> Result<()> {
    let project = Project::load(&ctx.root, slug)?;
    let enabled = set_routine_enabled(&project, name, to, "toggle", &crate::routine::journal_source(ctx.env))?;
    println!("routine `{name}` is now {}", if enabled { "enabled" } else { "disabled" });
    Ok(())
}

/// Whether a file looks like text: no NUL byte in its first 8 KB.
pub fn is_text(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = vec![0; 8192];
    let n = file.read(&mut buf).unwrap_or(0);
    !buf[..n].contains(&0)
}

/// `open-file <path>`: a text file opens in an editor in this terminal
/// (`$VISUAL`, else `$EDITOR`); anything else with the system opener. No
/// viewer, and no tab.
pub fn open_file(ctx: &Ctx, path: &Path) -> Result<()> {
    let path = std::fs::canonicalize(path).with_context(|| format!("{} does not exist", path.display()))?;
    if path.is_dir() || !is_text(&path) {
        return system_open(ctx, &path.to_string_lossy());
    }
    // herdr-core has no tabs to open one in: an editor here, for the caller's shell.
    let editor = ctx.env.var("VISUAL").or(ctx.env.var("EDITOR")).unwrap_or("vi");
    let status = std::process::Command::new(editor)
        .arg(&path)
        .status()
        .with_context(|| format!("could not run {editor}"))?;
    if !status.success() {
        bail!("{editor} exited with {status}");
    }
    Ok(())
}

pub fn system_open(ctx: &Ctx, target: &str) -> Result<()> {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let out = ctx.runner.run(&crate::runner::Cmd::new(opener, std::time::Duration::from_secs(10)).arg(target))?;
    if !out.success() {
        bail!("{opener} {target}: {}", out.error_text());
    }
    println!("opened {target}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // A file an older `hp` wrote: `max_parallel_threads` was a setting then and is
    // not one any more, so a leftover line has to read as ignored.
    const MD: &str = "+++\nname = \"Demo\" # the label\ngoal = \"\"\nauto_resolve_days = 3\nmax_parallel_threads = 1000\nnudge = false\n\n[[repos]]\npath = \"/srv/app\"\n+++\n\n# Instructions\nBody with +++ inside\n";

    #[test]
    fn settings_are_edited_in_place_and_validated() {
        let edited = set_in(MD, "auto_resolve_days", "5").unwrap();
        assert!(edited.contains("auto_resolve_days = 5"));
        assert!(edited.contains("# the label"), "comments survive");
        assert!(edited.ends_with("\n# Instructions\nBody with +++ inside\n"));
        let (settings, body) = project::parse_project_md(&edited).unwrap();
        assert_eq!(settings.auto_resolve_days, 5);
        assert!(body.starts_with("# Instructions"));

        assert_eq!(project::parse_project_md(&set_in(MD, "auto_resolve_days", "0").unwrap()).unwrap().0.auto_resolve_days, 0, "0 = never");
        assert!(set_in(MD, "auto_resolve_days", "many").is_err());
        assert!(set_in(MD, "max_parallel_threads", "5").is_err(), "the setting is gone");
        assert!(set_in(MD, "thread_profile", "not a name").is_err());
        // `name` is a setting again: it is the label a person reads, and it
        // replaces the old line in place, comment and all.
        let named = set_in(MD, "name", "REXA").unwrap();
        assert_eq!(project::parse_project_md(&named).unwrap().0.name, "REXA");
        assert_eq!(named.matches("name = ").count(), 1, "replaced, never duplicated: {named}");
        assert!(set_in(MD, "name", "  ").is_err(), "an empty name is refused, not written");
        assert!(set_in(MD, "goal", "Ship it").is_err(), "`goal` is not a setting any more");
        // The old key is replaced by the new one, never duplicated.
        let old = set_in("+++\nthread_agent = \"claude\"\n+++\n", "thread_agent", "luna").unwrap();
        assert_eq!(old, "+++\nthread_profile = \"luna\"\n+++\n");
        assert_eq!(project::parse_project_md(&set_in(&old, "coordinator_profile", "sol").unwrap()).unwrap().0.coordinator_profile, "sol");
        assert!(set_in(MD, "whatever", "x").is_err());
        // A `goal` line left by an older hp stays where it is and reads as
        // nothing; another setting edits the file beside it.
        let edited = set_in(MD, "auto_resolve_days", "9").unwrap();
        assert!(edited.contains("goal = \"\""), "{edited}");
        assert_eq!(project::parse_project_md(&edited).unwrap().0.auto_resolve_days, 9);
        // `coordinator_turn_limit` is a string setting (`10m`, `5m`, `off`) and
        // an unreadable value is refused here rather than written for the
        // ticker to complain about on every tick.
        let limited = set_in(MD, "coordinator_turn_limit", "off").unwrap();
        assert!(limited.contains("coordinator_turn_limit = \"off\""), "{limited}");
        assert_eq!(project::parse_project_md(&limited).unwrap().0.coordinator_turn_limit, crate::project::TurnLimit::Off);
        assert_eq!(project::parse_project_md(&set_in(MD, "coordinator_turn_limit", "5m").unwrap()).unwrap().0.coordinator_turn_limit.secs(), Some(300));
        assert!(set_in(MD, "coordinator_turn_limit", "abc").is_err());
        assert!(set_in(MD, "coordinator_turn_limit", "0m").is_err());
        // `auto_resolve_nopr` is the same shape (`15m`, `off`), and off is the
        // default: a project that never sets it reads as off.
        let nopr = set_in(MD, "auto_resolve_nopr", "15m").unwrap();
        assert!(nopr.contains("auto_resolve_nopr = \"15m\""), "{nopr}");
        assert_eq!(project::parse_project_md(&nopr).unwrap().0.auto_resolve_nopr.secs(), Some(900));
        assert_eq!(project::parse_project_md(&set_in(&nopr, "auto_resolve_nopr", "off").unwrap()).unwrap().0.auto_resolve_nopr, crate::project::NoprWindow::Off);
        assert_eq!(project::parse_project_md(MD).unwrap().0.auto_resolve_nopr, crate::project::NoprWindow::Off, "unset reads as off");
        assert!(set_in(MD, "auto_resolve_nopr", "soon").is_err());
        assert!(set_in(MD, "auto_resolve_nopr", "0m").is_err());
        // `base` is the ref a worktree thread starts from: a ref, so no
        // whitespace, and never empty — the line is the setting, and removing
        // it is a hand edit.
        let based = set_in(MD, "base", "port/herdr-core").unwrap();
        assert!(based.contains("base = \"port/herdr-core\""), "{based}");
        assert_eq!(project::parse_project_md(&based).unwrap().0.base, "port/herdr-core");
        assert_eq!(project::parse_project_md(&set_in(&based, "base", "origin/main").unwrap()).unwrap().0.base, "origin/main", "set again in place");
        assert!(set_in(MD, "base", "").is_err(), "an empty base is refused, not written");
        assert!(set_in(MD, "base", "port herdr core").is_err(), "a git ref has no whitespace");
        // `auto_resume_network` defaults to true and accepts on/true and off/false.
        assert!(project::parse_project_md(MD).unwrap().0.auto_resume_network);
        let net_off = set_in(MD, "auto_resume_network", "off").unwrap();
        assert!(!project::parse_project_md(&net_off).unwrap().0.auto_resume_network);
        let net_on = set_in(&net_off, "auto_resume_network", "on").unwrap();
        assert!(project::parse_project_md(&net_on).unwrap().0.auto_resume_network);
        let net_false = set_in(&net_on, "auto_resume_network", "false").unwrap();
        assert!(!project::parse_project_md(&net_false).unwrap().0.auto_resume_network);
        assert!(set_in(MD, "auto_resume_network", "maybe").is_err());
    }

    #[test]
    fn a_project_left_with_max_parallel_threads_still_reads_and_sets() {
        // The line is not a setting any more: it must not fail the parse…
        let (settings, body) = project::parse_project_md(MD).unwrap();
        assert_eq!((settings.name.as_str(), settings.auto_resolve_days), ("Demo", 3));
        assert_eq!(body, "# Instructions\nBody with +++ inside\n");
        // …nor `hp set`, which leaves the dead line where it is.
        let edited = set_in(MD, "nudge", "true").unwrap();
        assert!(edited.contains("max_parallel_threads = 1000"));
        let (settings, _) = project::parse_project_md(&edited).unwrap();
        assert!(settings.nudge);
    }

    #[test]
    fn goal_is_not_a_setting_any_more() {
        let err = set_in(MD, "goal", "Ship it").unwrap_err().to_string();
        assert!(err.contains("unknown setting `goal`"), "{err}");
    }

    #[test]
    fn repos_are_added_and_removed() {
        let added = set_in(MD, "repos.add", "/srv/lib").unwrap();
        let (settings, _) = project::parse_project_md(&added).unwrap();
        assert_eq!(settings.repos.len(), 2);
        assert!(set_in(&added, "repos.add", "/srv/lib").is_err());
        let removed = set_in(&added, "repos.remove", "/srv/app").unwrap();
        let (settings, _) = project::parse_project_md(&removed).unwrap();
        assert_eq!(settings.repos.len(), 1);
        assert_eq!(settings.repos[0].path, "/srv/lib");
        assert!(set_in(&removed, "repos.remove", "/nope").is_err());
        // What `new` writes: an empty inline array, then more keys.
        let fresh = "+++\nname = \"X\"\nrepos = []\nnudge = false\n+++\nBody\n";
        let added = set_in(fresh, "repos.add", "/x").unwrap();
        let (settings, body) = project::parse_project_md(&added).unwrap();
        assert_eq!((settings.repos.len(), settings.nudge, body.as_str()), (1, false, "Body\n"));
        // A file with no repos yet.
        let bare = "+++\nname = \"X\"\n+++\n";
        let added = set_in(bare, "repos.add", "/x").unwrap();
        assert_eq!(project::parse_project_md(&added).unwrap().0.repos.len(), 1);
    }

    #[test]
    fn text_detection() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "hello").unwrap();
        std::fs::write(dir.path().join("b.png"), [0x89, 0x50, 0, 1]).unwrap();
        assert!(is_text(&dir.path().join("a.md")));
        assert!(!is_text(&dir.path().join("b.png")));
    }
}

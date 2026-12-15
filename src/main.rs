mod adopt;
mod app;
mod agents;
mod assign;
mod audit;
mod brief;
mod cli;
#[cfg(test)]
mod fake_hc;
mod command_link;
mod coordinator;
mod doctor;
mod core;
mod harness;
mod inbox;
mod lanes;
mod lifecycle;
mod names;
mod notes;
mod overview;
mod paths;
mod pr;
mod profiles;
mod profile_switch;
mod switch_history;
mod switch_ui;
mod progress;
mod prompt_box;
mod project;
mod rename;
mod routine;
mod runner;
mod safety;
mod session_reload;
mod skill;
mod skills;
mod settings;
mod labels;
mod shell;
mod sigpipe;
mod spaces;
mod steps;
mod stuck;
mod sweep;
mod tasks;
mod thread;
mod threads;
mod ticker;
mod trust_screen;
mod update;

/// Crate version plus a build identifier (short git hash and build time), so a
/// rebuilt binary always differs from the one a running ticker was started from.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("HP_BUILD_ID"));

/// `PATH` as this process received it, before [`extend_path`]: what the
/// user's shell resolves, for `doctor`'s command check.
pub static USER_PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// A herdr server that was not started from a login shell hands its plugins a
/// minimal `PATH`, so `gh`, `rsync` or the agent CLI may be missing for the
/// ticker although they work in the user's terminal. The usual install folders
/// are appended (never prepended: what the user's `PATH` resolves still wins).
fn extend_path() {
    let current = std::env::var_os("PATH").unwrap_or_default();
    let _ = USER_PATH.set(current.to_string_lossy().into_owned());
    let mut dirs: Vec<std::path::PathBuf> = std::env::split_paths(&current).collect();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let mut extra: Vec<std::path::PathBuf> = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"].iter().map(Into::into).collect();
    if let Some(home) = home {
        extra.push(home.join(".local/bin"));
        extra.push(home.join(".cargo/bin"));
    }
    for dir in extra {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    if let Ok(joined) = std::env::join_paths(dirs) {
        // SAFETY: first thing in `main`, before any thread exists.
        unsafe { std::env::set_var("PATH", joined) };
    }
}

fn main() {
    sigpipe::restore();
    extend_path();
    if let Err(error) = cli::run() {
        eprintln!("hp: {error:#}");
        std::process::exit(1);
    }
}

use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn git_stdout(args: &[&str]) -> Option<String> {
    Command::new("git")
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn emit_git_rerun_hints() {
    let Some(head_path) = git_stdout(&["rev-parse", "--git-path", "HEAD"]) else {
        return;
    };
    if Path::new(&head_path).exists() {
        println!("cargo:rerun-if-changed={head_path}");
    }
    if let Ok(head_contents) = std::fs::read_to_string(&head_path)
        && let Some(reference) = head_contents.trim().strip_prefix("ref: ")
        && let Some(ref_path) = git_stdout(&["rev-parse", "--git-path", reference.trim()])
    {
        let path = Path::new(&ref_path);
        if path.exists() {
            println!("cargo:rerun-if-changed={ref_path}");
        } else {
            // Loose ref is packed in `packed-refs`; watch the nearest existing
            // parent directory so creating the loose ref on a new commit still
            // invalidates the build script.
            let mut ancestor = path.parent();
            while let Some(dir) = ancestor {
                if dir.exists() {
                    println!("cargo:rerun-if-changed={}", dir.display());
                    break;
                }
                ancestor = dir.parent();
            }
        }
    }
    if let Some(packed_refs) = git_stdout(&["rev-parse", "--git-path", "packed-refs"])
        && Path::new(&packed_refs).exists()
    {
        println!("cargo:rerun-if-changed={packed_refs}");
    }
}

fn main() {
    // Explicit rerun-if-changed keeps `cargo build` / `cargo test` from
    // recompiling and relinking when nothing changed, while `touch build.rs`
    // still forces a fresh build id.
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=skill");
    emit_git_rerun_hints();

    let hash = git_stdout(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "nogit".to_string());
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!("cargo:rustc-env=HP_BUILD_ID={hash}.{secs}");
}

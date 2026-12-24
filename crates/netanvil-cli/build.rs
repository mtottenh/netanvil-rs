use std::path::Path;
use std::process::Command;

fn main() {
    // Embed git revision so startup logs identify exactly which build is running.
    let git_hash = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into());

    let git_dirty = Command::new("git")
        .args(["diff", "--quiet", "HEAD"])
        // Without writing to the index, which would cause another build.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .status()
        .map(|s| if s.success() { "" } else { "-dirty" })
        .unwrap_or("");

    println!("cargo:rustc-env=NETANVIL_GIT_HASH={git_hash}{git_dirty}");
    println!("cargo:rerun-if-changed=build.rs");
    // Re-run if HEAD changes (new commit) or working tree changes. In a linked
    // worktree these files are elsewhere, and Cargo would run this script on
    // every build for one that does not exist.
    for file in ["HEAD", "index"] {
        let path = Command::new("git")
            .args(["rev-parse", "--git-path", file])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        if let Some(path) = path.filter(|path| Path::new(path).exists()) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}

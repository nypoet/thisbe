//! Remembers which commit the program is built from, so people can tell two builds apart.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let here = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets this");
    let git = |arguments: &[&str]| -> Option<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&here)
            .args(arguments)
            .output()
            .ok()?;
        let text = String::from_utf8(output.stdout).ok()?;
        (output.status.success() && !text.trim().is_empty()).then(|| text.trim().to_owned())
    };
    // Source code unpacked inside another repository must not take that one's commit.
    if git(&["rev-parse", "--show-prefix"]).is_some() {
        return;
    }
    let Some(log) = git(&["log", "-1", "--abbrev=7", "--format=%h %ct"]) else {
        return;
    };
    let Some((commit, time)) = log.split_once(' ') else {
        return;
    };
    println!("cargo::rustc-env=THISBE_COMMIT={commit}");
    println!("cargo::rustc-env=THISBE_COMMIT_TIME={time}");
    // Changes with every commit and checkout.
    if let Some(folder) = git(&["rev-parse", "--absolute-git-dir"]) {
        let history = Path::new(&folder).join("logs").join("HEAD");
        if history.exists() {
            println!("cargo::rerun-if-changed={}", history.display());
        }
    }
}

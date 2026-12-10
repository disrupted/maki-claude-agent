#![allow(dead_code)]

pub mod cli;
pub mod script;
pub mod sidecar;

use std::path::{Path, PathBuf};
use std::process::Command;

/// Set by a crate outside the sidecar crate that runs these helpers against the debug build.
const ROOT_ENV: &str = "MAKI_CLAUDE_AGENT_ROOT";

fn root() -> Option<PathBuf> {
    std::env::var_os(ROOT_ENV).map(PathBuf::from)
}

pub fn bin(name: &str) -> PathBuf {
    if let Some(root) = root() {
        return root.join("target/debug").join(name);
    }
    let Some(sidecar) = option_env!("CARGO_BIN_EXE_maki-claude-agent") else {
        panic!("{ROOT_ENV} must name the maki-claude-agent repo outside its sidecar crate");
    };
    Path::new(sidecar).with_file_name(name)
}

pub fn pinned_claude_version() -> String {
    let path = root()
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
        .join("mise.toml");
    let mise: toml::Table = std::fs::read_to_string(&path)
        .expect("read mise.toml")
        .parse()
        .expect("parse mise.toml");
    mise["tools"]["claude"]
        .as_str()
        .expect("tools.claude in mise.toml")
        .to_owned()
}

pub fn assert_pinned_claude() {
    let output = Command::new("claude")
        .arg("--version")
        .output()
        .expect("run claude --version");
    let stdout = String::from_utf8(output.stdout).expect("utf-8 version");
    let installed = stdout.split_whitespace().next().unwrap_or_default();
    assert_eq!(
        installed,
        pinned_claude_version(),
        "claude on PATH is not the pinned version"
    );
}

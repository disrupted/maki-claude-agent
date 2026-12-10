use std::io::{BufRead, BufReader, Lines, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

const STRIPPED_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
];

/// A bare `claude -p` in stream-json mode on the signed-in subscription, for live tests.
pub struct Cli {
    pub session_id: String,
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
}

impl Cli {
    pub fn start(cwd: &Path, model: &str, effort: &str) -> Self {
        let session_id = uuid::Uuid::new_v4().to_string();
        let mut cmd = Command::new("claude");
        cmd.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--model",
            model,
            "--effort",
            effort,
            "--thinking-display",
            "summarized",
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--tools",
            "",
            "--system-prompt",
            "Be brief.",
            "--session-id",
            &session_id,
        ])
        .current_dir(cwd)
        .env("CLAUDE_CODE_ENTRYPOINT", "maki")
        .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
        .env("CLAUDE_CODE_MAX_RETRIES", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
        for key in STRIPPED_ENV {
            cmd.env_remove(key);
        }
        let mut child = cmd.spawn().expect("start claude");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        Self {
            session_id,
            child,
            stdin,
            stdout,
        }
    }

    pub fn send(&mut self, line: &Value) {
        writeln!(self.stdin, "{line}").expect("write to claude");
    }

    pub fn user(&mut self, text: &str, query: bool) {
        let mut line = json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": text}]}});
        if !query {
            line["shouldQuery"] = false.into();
        }
        self.send(&line);
    }

    /// Every line up to and including the next `result`.
    pub fn until_result(&mut self) -> Vec<Value> {
        let mut events = Vec::new();
        for line in self.stdout.by_ref() {
            let Ok(event) = serde_json::from_str::<Value>(&line.expect("read from claude")) else {
                continue;
            };
            let done = event["type"] == "result";
            events.push(event);
            if done {
                return events;
            }
        }
        panic!("claude exited before a result: {events:?}");
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A temp cwd whose saved sessions in the default config dir go away with it, also on panic.
pub struct Project {
    pub dir: tempfile::TempDir,
}

impl Project {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let config = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".claude")));
        let (Some(config), Ok(cwd)) = (config, self.dir.path().canonicalize()) else {
            return;
        };
        let name: String = cwd
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let _ = std::fs::remove_dir_all(config.join("projects").join(name));
    }
}

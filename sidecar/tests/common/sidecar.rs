use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

pub struct Sidecar {
    child: Child,
    _home: Option<tempfile::TempDir>,
    log: Arc<Mutex<Vec<String>>>,
    pub url: String,
    pub token: String,
}

pub struct Reply {
    pub status: u16,
    pub events: Vec<Value>,
    pub error: Option<Value>,
    pub pings: usize,
}

impl Reply {
    pub fn types(&self) -> Vec<&str> {
        self.events
            .iter()
            .map(|e| e["type"].as_str().unwrap_or_default())
            .collect()
    }

    pub fn stop_reason(&self) -> &Value {
        &self
            .events
            .iter()
            .find(|e| e["type"] == "message_delta")
            .expect("message_delta")["delta"]["stop_reason"]
    }

    pub fn blocks(&self) -> Vec<Value> {
        let mut blocks: Vec<Value> = Vec::new();
        let mut json = Vec::<String>::new();
        for e in &self.events {
            match e["type"].as_str() {
                Some("content_block_start") => {
                    blocks.push(e["content_block"].clone());
                    json.push(String::new());
                }
                Some("content_block_delta") => {
                    let i = e["index"].as_u64().unwrap() as usize;
                    let d = &e["delta"];
                    match d["type"].as_str() {
                        Some("text_delta") => append(&mut blocks[i]["text"], &d["text"]),
                        Some("thinking_delta") => {
                            append(&mut blocks[i]["thinking"], &d["thinking"])
                        }
                        Some("signature_delta") => {
                            append(&mut blocks[i]["signature"], &d["signature"])
                        }
                        Some("input_json_delta") => {
                            json[i].push_str(d["partial_json"].as_str().unwrap())
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        for (block, json) in blocks.iter_mut().zip(json) {
            if block["type"] == "tool_use" && !json.is_empty() {
                block["input"] = serde_json::from_str(&json).unwrap();
            }
        }
        blocks
    }

    /// The answer as maki sends it back in the next request.
    pub fn assistant(&self) -> Value {
        let content: Vec<Value> = self.blocks().iter().map(maki_block).collect();
        json!({"role": "assistant", "content": content})
    }

    pub fn usage(&self, field: &str) -> u64 {
        self.events
            .iter()
            .filter_map(|e| match e["type"].as_str() {
                Some("message_start") => e["message"]["usage"][field].as_u64(),
                Some("message_delta") => e["usage"][field].as_u64(),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }
}

/// maki keeps only the fields of its own content types, so it drops `caller` and `citations`.
fn maki_block(block: &Value) -> Value {
    let keep: &[&str] = match block["type"].as_str() {
        Some("text") => &["type", "text"],
        Some("thinking") => &["type", "thinking", "signature"],
        Some("redacted_thinking") => &["type", "data"],
        Some("tool_use") => &["type", "id", "name", "input"],
        _ => return block.clone(),
    };
    let map = block.as_object().unwrap();
    keep.iter()
        .filter_map(|k| map.get(*k).map(|v| (k.to_string(), v.clone())))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

fn append(target: &mut Value, text: &Value) {
    let joined = format!(
        "{}{}",
        target.as_str().unwrap_or_default(),
        text.as_str().unwrap_or_default()
    );
    *target = joined.into();
}

pub fn fake_claude() -> PathBuf {
    let path = super::bin("fake-claude");
    assert!(
        path.exists(),
        "{} is missing, build the workspace first",
        path.display()
    );
    path
}

impl Sidecar {
    pub fn start(claude: &Path, cwd: &Path, envs: &[(&str, OsString)]) -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut sidecar = Self::start_in(home.path(), claude, cwd, envs, &[]);
        sidecar._home = Some(home);
        sidecar
    }

    /// Keeps the state dir, the CLI config dir and its tmp dir under `home`, so restarts can share them.
    pub fn start_in(
        home: &Path,
        claude: &Path,
        cwd: &Path,
        envs: &[(&str, OsString)],
        args: &[&str],
    ) -> Self {
        std::fs::create_dir_all(home.join("config")).unwrap();
        let mut cmd = Command::new(super::bin("maki-claude-agent"));
        cmd.arg("--claude")
            .arg(claude)
            .arg("--state-dir")
            .arg(home.join("state"))
            .args(args)
            .current_dir(cwd)
            .env("CLAUDE_CONFIG_DIR", home.join("config"))
            .env("CLAUDE_CODE_TMPDIR", home.join("tmp"))
            .env_remove("CLAUDE_CODE_ENTRYPOINT")
            .envs(envs.iter().map(|(k, v)| (k, v)));
        Self::spawn(cmd)
    }

    /// Runs the `claude` on PATH with the inherited config dir, so the CLI uses the signed-in subscription.
    pub fn live(state: &Path, cwd: &Path) -> Self {
        let mut cmd = Command::new(super::bin("maki-claude-agent"));
        cmd.arg("--state-dir").arg(state).current_dir(cwd);
        Self::spawn(cmd)
    }

    fn spawn(mut cmd: Command) -> Self {
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start sidecar");
        let log = Arc::new(Mutex::new(Vec::new()));
        let stderr = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&log);
        std::thread::spawn(move || {
            for line in stderr.lines().map_while(Result::ok) {
                eprintln!("{line}");
                sink.lock().unwrap().push(line);
            }
        });
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .expect("ready line");
        let ready: Value = serde_json::from_str(&line).expect("ready line is JSON");
        Self {
            child,
            _home: None,
            log,
            url: format!("http://127.0.0.1:{}", ready["port"]),
            token: ready["token"].as_str().unwrap().to_owned(),
        }
    }

    pub fn logged(&self, text: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.contains(text))
            .count()
    }

    pub async fn post(&self, session: &str, body: &Value) -> Reply {
        self.post_with_token(session, body, &self.token).await
    }

    pub async fn post_with_token(&self, session: &str, body: &Value, token: &str) -> Reply {
        let resp = reqwest::Client::new()
            .post(format!("{}/v1/messages", self.url))
            .header("authorization", format!("Bearer {token}"))
            .header("x-maki-session-id", session)
            .header("anthropic-version", "2023-06-01")
            .json(body)
            .send()
            .await
            .expect("post /v1/messages");
        let status = resp.status().as_u16();
        let is_sse = resp
            .headers()
            .get("content-type")
            .is_some_and(|v| v.to_str().unwrap().starts_with("text/event-stream"));
        let text = resp.text().await.expect("response body");
        if !is_sse {
            return Reply {
                status,
                events: Vec::new(),
                error: Some(serde_json::from_str(&text).expect("error body is JSON")),
                pings: 0,
            };
        }
        let mut events = Vec::new();
        let mut error = None;
        let mut pings = 0;
        for chunk in text.split("\n\n") {
            let Some(data) = chunk.lines().find_map(|l| l.strip_prefix("data: ")) else {
                continue;
            };
            let event: Value = serde_json::from_str(data).expect("SSE data is JSON");
            if event["type"] == "error" {
                error = Some(event);
            } else if event["type"] == "ping" {
                pings += 1;
            } else {
                events.push(event);
            }
        }
        Reply {
            status,
            events,
            error,
            pings,
        }
    }
}

impl Sidecar {
    /// Reads the stream until `wanted` events of `kind` arrived, then drops the connection like a cancelled maki turn.
    pub async fn post_and_cancel(&self, session: &str, body: &Value, kind: &str, wanted: usize) {
        let mut resp = reqwest::Client::new()
            .post(format!("{}/v1/messages", self.url))
            .header("authorization", format!("Bearer {}", self.token))
            .header("x-maki-session-id", session)
            .json(body)
            .send()
            .await
            .expect("post /v1/messages");
        let mut text = String::new();
        while text.matches(&format!("event: {kind}\n")).count() < wanted {
            let chunk = resp.chunk().await.expect("read the stream");
            let chunk = chunk.unwrap_or_else(|| panic!("the stream ended early: {text}"));
            text.push_str(&String::from_utf8_lossy(&chunk));
        }
    }
}

pub struct ClientRun {
    pub ok: bool,
    pub out: Value,
    pub stderr: String,
}

/// Runs `maki-claude-agent client <query>` the way the Lua hooks do.
pub fn client(port: &str, token: &str, query: &str) -> ClientRun {
    let output = Command::new(super::bin("maki-claude-agent"))
        .args(["client", query])
        .env("MAKI_CLAUDE_AGENT_PORT", port)
        .env("MAKI_CLAUDE_AGENT_TOKEN", token)
        .output()
        .expect("run the client");
    let stdout = String::from_utf8_lossy(&output.stdout);
    ClientRun {
        ok: output.status.success(),
        out: serde_json::from_str(stdout.trim()).unwrap_or(Value::Null),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

impl Sidecar {
    pub fn port(&self) -> &str {
        self.url.rsplit(':').next().unwrap()
    }

    pub fn client(&self, query: &str) -> ClientRun {
        client(self.port(), &self.token, query)
    }

    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn maki_body(messages: Value) -> Value {
    json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 32768,
        "stream": true,
        "thinking": {"type": "adaptive", "display": "summarized"},
        "output_config": {"effort": "low"},
        "system": [{"type": "text", "text": "You are maki.", "cache_control": {"type": "ephemeral"}}],
        "tools": [{
            "name": "read",
            "description": "Read a file.",
            "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
            "cache_control": {"type": "ephemeral"},
        }],
        "messages": messages,
    })
}

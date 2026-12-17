use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};
use tracing::{debug, info, warn};

use crate::account::Account;
use crate::anthropic::{ApiError, Config, assistant_message};
use crate::{inner_names, mcp};

const STRIPPED_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AWS_API_KEY",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_EXTRA_BODY",
    "CLAUDE_CODE_RETRY_WATCHDOG",
    "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
];
const ENTRYPOINT_ENV: &str = "CLAUDE_CODE_ENTRYPOINT";
const DEFAULT_ENTRYPOINT: &str = "maki";
const STRIPPED_ENV_PREFIXES: &[&str] = &["ANTHROPIC_FOUNDRY_"];

const CHILD_ENV: &[(&str, &str)] = &[
    ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
    ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
    ("ENABLE_CLAUDEAI_MCP_SERVERS", "false"),
    ("DISABLE_AUTO_COMPACT", "1"),
    ("DISABLE_COMPACT", "1"),
    ("CLAUDE_CODE_MAX_RETRIES", "0"),
    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
    ("ENABLE_TOOL_SEARCH", "false"),
    ("CLAUDE_CODE_TOTAL_TOKENS_REMINDER", "off"),
    ("DISABLE_TELEMETRY", "1"),
    ("DISABLE_ERROR_REPORTING", "1"),
];

const STDERR_TAIL: usize = 20;
const EXIT_GRACE: Duration = Duration::from_secs(5);
const STDERR_DRAIN: Duration = Duration::from_secs(1);
const IMPORT_ACK: Duration = Duration::from_secs(20);
const ABORT_GRACE: Duration = Duration::from_secs(2);
const TOOLS_RELOAD: Duration = Duration::from_secs(3);
const SHORT_CACHE_TTL: Duration = Duration::from_secs(300);
pub const LONG_CACHE_TTL: Duration = Duration::from_secs(3600);
const MISSING_RESULT: &str = "[Tool result missing due to internal error]";
const PERSISTED_OUTPUT: &str = "<persisted-output>";

pub struct Resume {
    pub session: String,
    pub at: String,
}

pub struct Launch {
    pub claude: PathBuf,
    pub cwd: PathBuf,
    pub system_file: PathBuf,
    pub config: Config,
    pub session_id: String,
    pub resume: Option<Resume>,
    pub silence_timeout: Duration,
}

pub fn args(launch: &Launch) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--model",
        &launch.config.model,
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
        "default",
        "--strict-mcp-config",
        "--setting-sources",
        "",
        "--disable-slash-commands",
        "--no-chrome",
        "--tools",
        "",
        "--system-prompt-file",
    ]
    .map(str::to_owned)
    .into();
    args.push(launch.system_file.to_string_lossy().into_owned());
    args.extend(["--system-prompt-snapshot".into(), "off".into()]);
    if let Some(effort) = &launch.config.effort {
        args.extend(["--effort".into(), effort.clone()]);
    }
    args.extend([
        "--thinking-display".into(),
        launch.config.display.cli_flag().into(),
        "--mcp-config".into(),
        json!({"mcpServers": {mcp::SERVER: {"type": "sdk", "name": mcp::SERVER}}}).to_string(),
        "--session-id".into(),
        launch.session_id.clone(),
    ]);
    if let Some(resume) = &launch.resume {
        args.extend([
            "--resume".into(),
            resume.session.clone(),
            "--fork-session".into(),
            "--resume-session-at".into(),
            resume.at.clone(),
        ]);
    }
    args
}

/// A response that only read from the cache refreshes the entries it read, so it leaves the TTL as it was.
fn written_ttl(usage: &Value) -> Option<Duration> {
    usage["cache_creation"]
        .as_object()?
        .iter()
        .filter(|(_, tokens)| tokens.as_u64().unwrap_or(0) > 0)
        .filter_map(|(field, _)| ttl_of(field))
        .max()
}

fn ttl_of(field: &str) -> Option<Duration> {
    let ttl = field
        .strip_prefix("ephemeral_")?
        .strip_suffix("_input_tokens")?;
    let (count, unit) = ttl.split_at(ttl.len().checked_sub(1)?);
    let secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return None,
    };
    Some(Duration::from_secs(count.parse::<u64>().ok()? * secs))
}

pub fn warm_until(shared: &Shared, started: std::time::Instant) -> std::time::Instant {
    let last = shared.last_call.map_or(started, |call| call.max(started));
    last + shared.cache_ttl.unwrap_or(SHORT_CACHE_TTL)
}

pub fn start_error(claude: &Path, err: &io::Error) -> String {
    if err.kind() != io::ErrorKind::NotFound {
        return format!("could not start claude: {err}");
    }
    if claude.components().count() > 1 {
        format!("could not find the claude CLI at {}", claude.display())
    } else {
        format!(
            "could not find `{}` on maki's PATH. Install Claude Code, then restart maki",
            claude.display()
        )
    }
}

pub fn base_command(claude: &Path, cwd: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(claude);
    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, _) in std::env::vars_os() {
        let key = key.to_string_lossy();
        if STRIPPED_ENV.contains(&key.as_ref())
            || STRIPPED_ENV_PREFIXES.iter().any(|p| key.starts_with(p))
        {
            cmd.env_remove(key.as_ref());
        }
    }
    cmd.envs(CHILD_ENV.iter().copied());
    if std::env::var_os(ENTRYPOINT_ENV).is_none() {
        cmd.env(ENTRYPOINT_ENV, DEFAULT_ENTRYPOINT);
    }
    cmd
}

fn command(launch: &Launch) -> tokio::process::Command {
    let mut cmd = base_command(&launch.claude, &launch.cwd);
    cmd.args(args(launch));
    if let Some(max_tokens) = launch.config.max_tokens {
        cmd.env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", max_tokens.to_string());
    }
    cmd
}

pub enum Input {
    /// Writes the `import` lines, waiting for each held user line to be confirmed, then `line`.
    User {
        import: Vec<Value>,
        line: Value,
    },
    ToolResults(Vec<Value>),
}

#[derive(Debug)]
pub enum Out {
    Event(Value),
    Error(ApiError),
}

pub struct Turn {
    pub input: Input,
    pub sink: mpsc::Sender<Out>,
}

pub struct Control {
    pub request: Value,
    pub reply: oneshot::Sender<Result<Value, String>>,
}

pub enum Command {
    Control(Control),
    Tools {
        tools: Vec<Value>,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

#[derive(Default)]
pub struct Shared {
    pub history: Vec<Value>,
    /// The uuid of the last block of each assistant message the CLI has saved, by position.
    pub uuids: Vec<Option<String>>,
    pub awaiting: Option<Vec<String>>,
    pub busy: bool,
    pub dead: bool,
    pub last_call: Option<std::time::Instant>,
    pub cache_ttl: Option<Duration>,
}

pub struct Handle {
    pub shared: Arc<Mutex<Shared>>,
    pub turns: mpsc::Sender<Turn>,
    pub commands: mpsc::Sender<Command>,
    pub config: Config,
}

pub fn spawn(launch: Launch, account: Arc<Account>) -> io::Result<Handle> {
    std::fs::write(&launch.system_file, &launch.config.system)?;
    let mut child = command(&launch).spawn().inspect_err(|_| {
        let _ = std::fs::remove_file(&launch.system_file);
    })?;
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    let tail = Arc::new(Mutex::new(VecDeque::new()));
    let stderr_tail = tail.clone();
    let stderr_done = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            debug!(target: "claude::stderr", "{line}");
            let mut tail = stderr_tail.lock().unwrap();
            if tail.len() == STDERR_TAIL {
                tail.pop_front();
            }
            tail.push_back(line);
        }
    });

    let shared = Arc::new(Mutex::new(Shared::default()));
    let (turns, turns_rx) = mpsc::channel(1);
    let (commands, commands_rx) = mpsc::channel(4);
    let actor = Actor {
        account,
        silence_timeout: launch.silence_timeout,
        last_output: Instant::now(),
        aborting: None,
        interrupted: false,
        api_error: None,
        tools_wait: None,
        pending: HashMap::new(),
        next_control: 0,
        child,
        stdin,
        shared: shared.clone(),
        tools: launch.config.tools.clone(),
        stderr: tail,
        stderr_done: Some(stderr_done),
        sink: None,
        import: VecDeque::new(),
        line: None,
        held: None,
        blocks: Vec::new(),
        last_uuid: None,
        stop_reason: None,
        finishing: false,
        streamed: HashSet::new(),
        results: HashMap::new(),
        parked: HashMap::new(),
        tool_inputs: HashMap::new(),
    };
    let system_file = launch.system_file.clone();
    tokio::spawn(async move {
        actor
            .run(BufReader::new(stdout), turns_rx, commands_rx)
            .await;
        let _ = std::fs::remove_file(system_file);
    });
    Ok(Handle {
        shared,
        turns,
        commands,
        config: launch.config,
    })
}

struct Actor {
    account: Arc<Account>,
    silence_timeout: Duration,
    last_output: Instant,
    aborting: Option<Instant>,
    interrupted: bool,
    api_error: Option<(String, String)>,
    tools_wait: Option<(Instant, oneshot::Sender<Result<(), String>>)>,
    pending: HashMap<String, oneshot::Sender<Result<Value, String>>>,
    next_control: u64,
    child: Child,
    stdin: ChildStdin,
    shared: Arc<Mutex<Shared>>,
    tools: Vec<Value>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    stderr_done: Option<JoinHandle<()>>,
    sink: Option<mpsc::Sender<Out>>,
    import: VecDeque<Value>,
    line: Option<Value>,
    held: Option<Instant>,
    blocks: Vec<Value>,
    tool_inputs: HashMap<u64, inner_names::Rewriter>,
    last_uuid: Option<String>,
    stop_reason: Option<String>,
    finishing: bool,
    streamed: HashSet<String>,
    results: HashMap<String, Value>,
    parked: HashMap<String, (Value, Value)>,
}

enum Stop {
    Aborted,
    Failed(ApiError),
    Import(ApiError),
}

fn fail(message: impl Into<String>) -> Stop {
    Stop::Failed(ApiError::process(message))
}

/// A retry takes the fork path, which rebuilds the conversation from maki's history, so this one stays retryable.
fn diverged(text: &str) -> Stop {
    Stop::Failed(ApiError::internal(format!(
        "claude changed the conversation: {text}"
    )))
}

impl From<io::Error> for Stop {
    fn from(err: io::Error) -> Self {
        fail(format!("writing to claude failed: {err}"))
    }
}

async fn closed(sink: Option<&mpsc::Sender<Out>>) {
    match sink {
        Some(sink) => sink.closed().await,
        None => std::future::pending().await,
    }
}

impl Actor {
    async fn run(
        mut self,
        stdout: BufReader<tokio::process::ChildStdout>,
        mut turns: mpsc::Receiver<Turn>,
        mut commands: mpsc::Receiver<Command>,
    ) {
        let mut lines = stdout.lines();
        let reason = loop {
            let sink = self.sink.clone();
            let watching = self.sink.is_some() && self.held.is_none() && self.aborting.is_none();
            let silent_until = self.last_output + self.silence_timeout;
            let tools_deadline = self.tools_wait.as_ref().map(|(at, _)| *at);
            let step = tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(line)) => {
                        self.last_output = Instant::now();
                        self.on_line(&line).await
                    }
                    Ok(None) => Err(fail(self.exit_message("claude exited").await)),
                    Err(err) => Err(fail(format!("reading from claude failed: {err}"))),
                },
                turn = turns.recv(), if self.accepting() => match turn {
                    Some(turn) => self.start(turn).await,
                    None => break None,
                },
                Some(command) = commands.recv() => self.command(command).await,
                () = closed(sink.as_ref()), if sink.is_some() && self.aborting.is_none() => self.abort().await,
                () = sleep_until(self.aborting.unwrap_or_else(Instant::now)), if self.aborting.is_some() => Err(Stop::Aborted),
                () = sleep_until(self.held.unwrap_or_else(Instant::now)), if self.held.is_some() => {
                    Err(Stop::Import(ApiError::process(format!("the import failed: claude didn't confirm a held message within {} s", IMPORT_ACK.as_secs()))))
                }
                () = sleep_until(silent_until), if watching => {
                    Err(fail(format!("claude sent nothing for {} s", self.silence_timeout.as_secs())))
                }
                () = sleep_until(tools_deadline.unwrap_or_else(Instant::now)), if tools_deadline.is_some() => {
                    if let Some((_, reply)) = self.tools_wait.take() {
                        let _ = reply.send(Err("claude didn't fetch the new tool list".into()));
                    }
                    Err(fail("claude didn't fetch maki's new tool list"))
                }
            };
            if let Err(stop) = step {
                break Some(stop);
            }
        };
        match &reason {
            Some(Stop::Aborted) => info!("maki cancelled the turn, stopping its claude process"),
            Some(Stop::Failed(err) | Stop::Import(err)) => {
                warn!("claude process stopped: {}", err.message);
            }
            None => {}
        }
        self.shutdown(reason).await;
    }

    fn accepting(&self) -> bool {
        self.sink.is_none() && !self.finishing && self.aborting.is_none()
    }

    fn next_id(&mut self) -> String {
        self.next_control += 1;
        format!("maki-{}", self.next_control)
    }

    async fn exit_message(&mut self, what: &str) -> String {
        if let Some(done) = self.stderr_done.take() {
            let _ = tokio::time::timeout(STDERR_DRAIN, done).await;
        }
        let tail = self.stderr.lock().unwrap();
        if tail.is_empty() {
            what.to_owned()
        } else {
            format!("{what}: {}", Vec::from(tail.clone()).join("\n"))
        }
    }

    async fn shutdown(mut self, reason: Option<Stop>) {
        let busy = {
            let mut shared = self.shared.lock().unwrap();
            shared.dead = true;
            std::mem::replace(&mut shared.busy, false)
        };
        if let Some(sink) = self.sink.take() {
            let out = match reason {
                Some(Stop::Failed(err)) => Some(Out::Error(err)),
                Some(Stop::Import(err)) => Some(Out::Error(err)),
                Some(Stop::Aborted) | None => None,
            };
            if let Some(out) = out {
                let _ = sink.send(out).await;
            }
        }
        let grace = if busy {
            if !self.interrupted {
                let _ = self.interrupt().await;
            }
            ABORT_GRACE
        } else {
            EXIT_GRACE
        };
        drop(self.stdin);
        if tokio::time::timeout(grace, self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }

    async fn interrupt(&mut self) -> io::Result<()> {
        self.interrupted = true;
        let id = self.next_id();
        self.write(&json!({"type": "control_request", "request_id": id, "request": {"subtype": "interrupt"}}))
            .await
    }

    /// maki dropped the connection: the CLI is interrupted, and the process retired once the turn ends, since its history now has the cut answer.
    async fn abort(&mut self) -> Result<(), Stop> {
        self.sink = None;
        if self.held.is_some() {
            return Err(Stop::Aborted);
        }
        for (_, (request_id, rpc_id)) in std::mem::take(&mut self.parked) {
            self.mcp_reply(
                &request_id,
                mcp::call_error(&rpc_id, "maki cancelled the turn"),
            )
            .await?;
        }
        self.interrupt().await?;
        self.aborting = Some(Instant::now() + ABORT_GRACE);
        Ok(())
    }

    async fn command(&mut self, command: Command) -> Result<(), Stop> {
        match command {
            Command::Control(control) => self.control(control).await,
            Command::Tools { tools, reply } => {
                self.tools = tools;
                let id = self.next_id();
                self.write(&json!({"type": "control_request", "request_id": id, "request": {
                    "subtype": "mcp_message", "server_name": mcp::SERVER, "message": mcp::list_changed(),
                }}))
                .await?;
                self.tools_wait = Some((Instant::now() + TOOLS_RELOAD, reply));
                Ok(())
            }
        }
    }

    async fn write(&mut self, value: &Value) -> io::Result<()> {
        let mut line = value.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.flush().await
    }

    async fn start(&mut self, turn: Turn) -> Result<(), Stop> {
        self.sink = Some(turn.sink);
        self.last_output = Instant::now();
        match turn.input {
            Input::User { import, line } => {
                self.import = import.into();
                self.line = Some(line);
                self.advance().await?;
            }
            Input::ToolResults(blocks) => {
                for block in blocks {
                    let Some(id) = block["tool_use_id"].as_str().map(str::to_owned) else {
                        continue;
                    };
                    match self.parked.remove(&id) {
                        Some((request_id, rpc_id)) => {
                            self.streamed.remove(&id);
                            let response = mcp::call_result(&rpc_id, &block);
                            self.mcp_reply(&request_id, response).await?;
                        }
                        None => {
                            self.results.insert(id, block);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn advance(&mut self) -> Result<(), Stop> {
        while let Some(line) = self.import.pop_front() {
            self.write(&line).await?;
            if line["shouldQuery"] == false {
                self.held = Some(Instant::now() + IMPORT_ACK);
                return Ok(());
            }
        }
        self.held = None;
        if let Some(line) = self.line.take() {
            self.write(&line).await?;
        }
        Ok(())
    }

    async fn on_line(&mut self, line: &str) -> Result<(), Stop> {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            debug!("non-JSON line from claude: {line}");
            return Ok(());
        };
        if !event["parent_tool_use_id"].is_null() {
            return Ok(());
        }
        let kind = event["type"].as_str();
        if self.aborting.is_some() {
            return match kind {
                Some("result") => Err(Stop::Aborted),
                _ => Ok(()),
            };
        }
        if self.held.is_some() && matches!(kind, Some("stream_event" | "assistant")) {
            return Err(Stop::Import(ApiError::process(
                "the import failed: claude answered a held message",
            )));
        }
        match kind {
            Some("stream_event") => self.on_stream(event["event"].clone()).await,
            Some("assistant") => self.on_assistant(&event),
            Some("user") => on_user(&event),
            Some("control_request") => self.on_control(&event).await,
            Some("control_response") => {
                self.on_control_response(&event["response"]);
                Ok(())
            }
            Some("rate_limit_event") => {
                self.account.rate_limit(&event["rate_limit_info"]);
                Ok(())
            }
            Some("result") if self.held.is_some() => self.on_held_result(&event).await,
            Some("result") => self.on_result(&event),
            _ => Ok(()),
        }
    }

    async fn send(&mut self, out: Out) {
        if let Some(sink) = &self.sink {
            let _ = sink.send(out).await;
        }
    }

    async fn on_stream(&mut self, mut event: Value) -> Result<(), Stop> {
        if self.sink.is_none() {
            return Err(fail(format!(
                "claude streamed outside a turn: {}",
                event["type"]
            )));
        }
        match event["type"].as_str() {
            Some("message_start") => {
                self.blocks.clear();
                self.tool_inputs.clear();
                self.last_uuid = None;
                self.stop_reason = None;
                self.note_cache(&event["message"]["usage"]);
            }
            Some("content_block_start") => {
                let index = event["index"].as_u64();
                let block = &mut event["content_block"];
                if block["type"] == "tool_use"
                    && let Some(name) = block["name"].as_str()
                {
                    block["name"] = mcp::strip_prefix(name).to_owned().into();
                    if let Some(index) = index {
                        self.tool_inputs
                            .insert(index, inner_names::Rewriter::default());
                    }
                }
            }
            Some("content_block_delta") => {
                if let Some(rewriter) = event["index"]
                    .as_u64()
                    .and_then(|i| self.tool_inputs.get_mut(&i))
                    && let Some(partial) = event["delta"]["partial_json"].as_str()
                {
                    let partial = rewriter.push(partial);
                    if partial.is_empty() {
                        return Ok(());
                    }
                    event["delta"]["partial_json"] = partial.into();
                }
            }
            Some("content_block_stop") => {
                if let Some(index) = event["index"].as_u64()
                    && let Some(mut rewriter) = self.tool_inputs.remove(&index)
                {
                    let rest = rewriter.finish();
                    if !rest.is_empty() {
                        self.send(Out::Event(json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": {"type": "input_json_delta", "partial_json": rest},
                        })))
                        .await;
                    }
                }
            }
            Some("message_delta") => {
                self.stop_reason = event["delta"]["stop_reason"].as_str().map(str::to_owned);
                self.note_cache(&event["usage"]);
            }
            Some("message_stop") => {
                self.send(Out::Event(event)).await;
                self.finish_message();
                return Ok(());
            }
            _ => return Ok(()),
        }
        self.send(Out::Event(event)).await;
        Ok(())
    }

    fn note_cache(&self, usage: &Value) {
        let mut shared = self.shared.lock().unwrap();
        shared.last_call = Some(std::time::Instant::now());
        if let Some(ttl) = written_ttl(usage) {
            shared.cache_ttl = Some(ttl);
        }
    }

    fn on_assistant(&mut self, event: &Value) -> Result<(), Stop> {
        let message = &event["message"];
        if message["model"] == "<synthetic>" {
            let text = message["content"][0]["text"].as_str().unwrap_or_default();
            if let Some(kind) = event["error"].as_str() {
                self.api_error = Some((kind.to_owned(), text.to_owned()));
                return Ok(());
            }
            return Err(diverged(text));
        }
        if let Some(uuid) = event["uuid"].as_str() {
            self.last_uuid = Some(uuid.to_owned());
        }
        for block in message["content"].as_array().into_iter().flatten() {
            let mut block = block.clone();
            if block["type"] == "tool_use"
                && let Some(name) = block["name"].as_str()
            {
                block["name"] = mcp::strip_prefix(name).to_owned().into();
                inner_names::strip(&mut block["input"]);
            }
            self.blocks.push(block);
        }
        Ok(())
    }

    fn finish_message(&mut self) {
        let blocks = std::mem::take(&mut self.blocks);
        let tool_ids: Vec<String> = blocks
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .filter_map(|b| b["id"].as_str().map(str::to_owned))
            .collect();
        let awaiting = (self.stop_reason.as_deref() == Some("tool_use") && !tool_ids.is_empty())
            .then_some(tool_ids);
        self.finishing = awaiting.is_none();
        self.streamed = awaiting.iter().flatten().cloned().collect();
        self.results.clear();
        {
            let mut shared = self.shared.lock().unwrap();
            shared.history.push(assistant_message(blocks));
            shared.uuids.push(self.last_uuid.take());
            shared.awaiting = awaiting;
            shared.busy = false;
        }
        self.sink = None;
    }

    async fn on_held_result(&mut self, event: &Value) -> Result<(), Stop> {
        if event["subtype"] != "success" || event["num_turns"].as_u64().is_some_and(|n| n > 0) {
            return Err(Stop::Import(ApiError::process(format!(
                "the import failed: claude didn't hold a message: {}",
                event["result"]
            ))));
        }
        self.advance().await
    }

    fn on_result(&mut self, event: &Value) -> Result<(), Stop> {
        let (kind, api_error) = self.api_error.take().unzip();
        if self.sink.is_some() {
            let detail = event["result"]
                .as_str()
                .filter(|r| !r.is_empty())
                .map(str::to_owned)
                .or(api_error)
                .unwrap_or_else(|| {
                    let errors = event["errors"].as_array().into_iter().flatten();
                    let errors: Vec<&str> = errors.filter_map(Value::as_str).collect();
                    format!("{} {}", event["subtype"], errors.join("; "))
                });
            let status = event["api_error_status"].as_u64();
            if status.is_some() {
                return Err(Stop::Failed(ApiError::from_cli(status, &detail)));
            }
            if kind.as_deref() == Some("server_error") {
                return Err(Stop::Failed(ApiError::internal(detail)));
            }
            return Err(fail(format!("claude ended the turn early: {detail}")));
        }
        self.finishing = false;
        Ok(())
    }

    async fn on_control(&mut self, event: &Value) -> Result<(), Stop> {
        let request_id = event["request_id"].clone();
        let request = &event["request"];
        match request["subtype"].as_str() {
            Some("can_use_tool") => {
                let response = json!({"behavior": "allow", "updatedInput": request["input"]});
                self.control_success(&request_id, response).await?;
            }
            Some("mcp_message") => {
                let response = self.on_mcp(&request_id, &request["message"]);
                if let Some(response) = response {
                    self.mcp_reply(&request_id, response).await?;
                }
            }
            other => {
                let message = format!("unsupported control request: {}", other.unwrap_or("?"));
                self.write(&json!({"type": "control_response", "response": {
                    "subtype": "error", "request_id": request_id, "error": message,
                }}))
                .await?;
            }
        }
        Ok(())
    }

    async fn control(&mut self, control: Control) -> Result<(), Stop> {
        let id = self.next_id();
        self.write(
            &json!({"type": "control_request", "request_id": id, "request": control.request}),
        )
        .await?;
        self.pending.insert(id, control.reply);
        Ok(())
    }

    fn on_control_response(&mut self, response: &Value) {
        let Some(reply) = response["request_id"]
            .as_str()
            .and_then(|id| self.pending.remove(id))
        else {
            return;
        };
        let answer = match response["subtype"].as_str() {
            Some("success") => Ok(response["response"].clone()),
            _ => Err(response["error"]
                .as_str()
                .unwrap_or("claude refused the request")
                .to_owned()),
        };
        let _ = reply.send(answer);
    }

    fn on_mcp(&mut self, request_id: &Value, message: &Value) -> Option<Value> {
        let Some(id) = message.get("id") else {
            return Some(mcp::notification_ack());
        };
        let method = message["method"].as_str().unwrap_or_default();
        Some(match method {
            "initialize" => mcp::initialize(id),
            "tools/list" => {
                if let Some((_, reply)) = self.tools_wait.take() {
                    let _ = reply.send(Ok(()));
                }
                mcp::tools_list(id, &self.tools)
            }
            "tools/call" => {
                let params = &message["params"];
                let Some(tool_use_id) = params["_meta"]["claudecode/toolUseId"].as_str() else {
                    return Some(mcp::call_error(id, "tool call has no tool_use id"));
                };
                let streaming = self.blocks.iter().any(|b| b["id"] == tool_use_id);
                if !self.streamed.contains(tool_use_id) && !streaming {
                    return Some(mcp::call_error(id, "maki has no matching tool call"));
                }
                match self.results.remove(tool_use_id) {
                    Some(block) => {
                        self.streamed.remove(tool_use_id);
                        mcp::call_result(id, &block)
                    }
                    None => {
                        self.parked
                            .insert(tool_use_id.to_owned(), (request_id.clone(), id.clone()));
                        return None;
                    }
                }
            }
            _ => mcp::method_not_found(id, method),
        })
    }

    async fn mcp_reply(&mut self, request_id: &Value, response: Value) -> io::Result<()> {
        self.control_success(request_id, json!({"mcp_response": response}))
            .await
    }

    async fn control_success(&mut self, request_id: &Value, response: Value) -> io::Result<()> {
        self.write(&json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": request_id, "response": response,
        }}))
        .await
    }
}

fn on_user(event: &Value) -> Result<(), Stop> {
    let results = event["message"]["content"].as_array().into_iter().flatten();
    for result in results.filter(|b| b["type"] == "tool_result") {
        let texts = match &result["content"] {
            Value::String(text) => vec![text.as_str()],
            blocks => blocks
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|b| b["text"].as_str())
                .collect(),
        };
        if let Some(text) = texts
            .into_iter()
            .find(|t| *t == MISSING_RESULT || t.starts_with(PERSISTED_OUTPUT))
        {
            let text: String = text.chars().take(200).collect();
            return Err(diverged(&text));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::Display;

    #[test]
    fn the_cache_ttl_comes_from_what_a_response_wrote() {
        let usage = |h1: u64, m5: u64| json!({"cache_creation": {"ephemeral_1h_input_tokens": h1, "ephemeral_5m_input_tokens": m5}});
        assert_eq!(written_ttl(&usage(10, 0)), Some(LONG_CACHE_TTL));
        assert_eq!(written_ttl(&usage(0, 10)), Some(SHORT_CACHE_TTL));
        assert_eq!(written_ttl(&usage(0, 0)), None);
        assert_eq!(written_ttl(&json!({"cache_read_input_tokens": 5})), None);
        assert_eq!(
            written_ttl(
                &json!({"cache_creation": {"ephemeral_1h_input_tokens": 1, "ephemeral_24h_input_tokens": 1}})
            ),
            Some(Duration::from_secs(86400))
        );
        assert_eq!(
            written_ttl(&json!({"cache_creation": {"ephemeral_soon_input_tokens": 1}})),
            None
        );

        let start = std::time::Instant::now();
        let mut shared = Shared::default();
        assert_eq!(warm_until(&shared, start), start + SHORT_CACHE_TTL);
        shared.cache_ttl = Some(LONG_CACHE_TTL);
        let call = start + Duration::from_secs(10);
        shared.last_call = Some(call);
        assert_eq!(warm_until(&shared, start), call + LONG_CACHE_TTL);
    }

    #[test]
    fn start_error_names_the_missing_cli() {
        let missing = io::Error::from(io::ErrorKind::NotFound);
        assert!(start_error(Path::new("claude"), &missing).contains("`claude` on maki's PATH"));
        assert!(start_error(Path::new("/opt/claude"), &missing).contains("at /opt/claude"));
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        assert!(start_error(Path::new("claude"), &denied).starts_with("could not start claude:"));
    }

    fn launch(effort: Option<&str>) -> Launch {
        Launch {
            claude: "claude".into(),
            cwd: ".".into(),
            system_file: "/tmp/system.txt".into(),
            config: Config {
                model: "claude-sonnet-5-5".into(),
                system: String::new(),
                tools: Vec::new(),
                effort: effort.map(str::to_owned),
                max_tokens: None,
                display: Display::Summarized,
            },
            session_id: "s-new".into(),
            resume: None,
            silence_timeout: Duration::from_secs(600),
        }
    }

    #[test]
    fn launch_flags_match_design() {
        let args = args(&launch(Some("low"))).join(" ");
        assert_eq!(
            args,
            r#"-p --input-format stream-json --output-format stream-json --verbose --include-partial-messages --model claude-sonnet-5-5 --permission-prompt-tool stdio --permission-mode default --strict-mcp-config --setting-sources  --disable-slash-commands --no-chrome --tools  --system-prompt-file /tmp/system.txt --system-prompt-snapshot off --effort low --thinking-display summarized --mcp-config {"mcpServers":{"maki":{"name":"maki","type":"sdk"}}} --session-id s-new"#
        );
    }

    #[test]
    fn forks_resume_at_a_uuid() {
        let mut launch = launch(None);
        launch.resume = Some(Resume {
            session: "s-old".into(),
            at: "u-1".into(),
        });
        assert!(
            args(&launch).join(" ").ends_with(
                "--session-id s-new --resume s-old --fork-session --resume-session-at u-1"
            )
        );
    }

    #[test]
    fn missing_and_persisted_results_diverge() {
        let echo = |text: &str| json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t", "content": [{"type": "text", "text": text}]}]}});
        assert!(on_user(&echo("fine")).is_ok());
        assert!(on_user(&echo("[Image: source: /tmp/x.png]")).is_ok());
        assert!(on_user(&echo(MISSING_RESULT)).is_err());
        assert!(on_user(&echo("<persisted-output>\nsaved to x")).is_err());
    }

    #[test]
    fn progress_updates_launch_with_omitted_display() {
        let mut launch = launch(None);
        launch.config.display = Display::Updates;
        assert!(
            args(&launch)
                .join(" ")
                .contains("--thinking-display omitted")
        );
    }

    #[test]
    fn effort_is_optional() {
        assert!(!args(&launch(None)).contains(&"--effort".to_owned()));
    }
}

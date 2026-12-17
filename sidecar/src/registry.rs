use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

use crate::account::{Account, Probe};
use crate::anthropic::{ApiError, Config, TurnRequest, content, is_tool_result};
use crate::history::{self, Fingerprint};
use crate::index::{Branch, IndexEntry, Store};
use crate::process::{self, Command, Control, Handle, Input, Launch, Out, Resume, Turn};
use crate::rundir::RunDir;

const REAP_INTERVAL: Duration = Duration::from_secs(30);
const SINK_CAPACITY: usize = 64;
const SAVE_WAIT: Duration = Duration::from_secs(2);
const SAVE_POLL: Duration = Duration::from_millis(25);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Settings {
    pub claude: PathBuf,
    pub cwd: PathBuf,
    pub session_max_age: Duration,
    pub silence_timeout: Duration,
    pub usage_fresh: Duration,
}

pub struct Registry {
    settings: Settings,
    store: Arc<Store>,
    account: Arc<Account>,
    dir: RunDir,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// Keyed by the CLI session, since subagents share maki's session id.
    procs: HashMap<String, Entry>,
    next_id: u64,
    longest_ttl: Duration,
}

struct Entry {
    handle: Handle,
    maki: String,
    indexed: usize,
    last_used: Instant,
}

struct Plan {
    branch: Option<Branch>,
    import: Vec<Value>,
    line: Value,
}

impl Registry {
    pub fn new(settings: Settings, store: Store) -> io::Result<Self> {
        let dir = RunDir::create()?;
        let account = Account::new(Probe {
            claude: settings.claude.clone(),
            cwd: settings.cwd.clone(),
        });
        Ok(Self {
            settings,
            store: Arc::new(store),
            account: Arc::new(account),
            dir,
            inner: Mutex::default(),
        })
    }

    pub fn spawn_reaper(self: &Arc<Self>) {
        let registry = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(REAP_INTERVAL);
            loop {
                tick.tick().await;
                let Some(registry) = registry.upgrade() else {
                    break;
                };
                let live = registry.reap();
                let store = registry.store.clone();
                let longest = registry.inner.lock().unwrap().longest_ttl;
                let max_age = registry.settings.session_max_age.max(longest);
                drop(registry);
                let _ = tokio::task::spawn_blocking(move || store.sweep(&live, max_age)).await;
            }
        });
    }

    fn reap(&self) -> HashSet<String> {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        let mut longest = inner.longest_ttl;
        inner.procs.retain(|cc_session, entry| {
            let shared = entry.handle.shared.lock().unwrap();
            longest = longest.max(shared.cache_ttl.unwrap_or_default());
            let keep = !shared.dead
                && (shared.busy || now < process::warm_until(&shared, entry.last_used));
            if !keep {
                info!(session = entry.maki, cc_session, "stopping claude process");
            }
            keep
        });
        inner.longest_ttl = longest;
        inner.procs.keys().cloned().collect()
    }

    pub async fn models(&self) -> Result<Value, ApiError> {
        if let Some(models) = self.account.models() {
            return Ok(models);
        }
        self.account.probe(|a| a.models().is_some()).await?;
        self.account
            .models()
            .ok_or_else(|| ApiError::internal("claude listed no models"))
    }

    /// Fresh limits come from the cache, then from an idle live process, then from a probe while the last answer had none.
    pub async fn usage(&self) -> Result<Value, ApiError> {
        let usage_fresh = self.settings.usage_fresh;
        let fresh = |a: &Account| a.asked_age().is_some_and(|age| age < usage_fresh);
        if !fresh(&self.account) {
            match self.live_usage().await {
                Some(Ok(usage)) => self.account.record_usage(usage),
                Some(Err(err)) => warn!("get_usage on a live claude process failed: {err}"),
                None => {}
            }
        }
        if !fresh(&self.account) && self.account.lacks_limits() {
            let asked_before = self.account.asked_age().is_some();
            match self.account.probe(fresh).await {
                Err(err) if asked_before => warn!("the usage probe failed: {}", err.message),
                result => result?,
            }
        }
        self.account
            .usage()
            .ok_or_else(|| ApiError::internal("claude reported no usage"))
    }

    async fn live_usage(&self) -> Option<Result<Value, String>> {
        let commands = {
            let inner = self.inner.lock().unwrap();
            inner
                .procs
                .values()
                .filter(|e| {
                    let shared = e.handle.shared.lock().unwrap();
                    !shared.dead && !shared.busy && shared.awaiting.is_none()
                })
                .max_by_key(|e| e.last_used)?
                .handle
                .commands
                .clone()
        };
        let request = json!({"subtype": "get_usage"});
        Some(
            ask(&commands, |reply| {
                Command::Control(Control { request, reply })
            })
            .await,
        )
    }

    pub async fn turn(
        self: &Arc<Self>,
        session: &str,
        req: TurnRequest,
    ) -> Result<mpsc::Receiver<Out>, ApiError> {
        let (sink, rx) = mpsc::channel(SINK_CAPACITY);
        let fingerprints = history::fingerprints(&req.messages);
        if let Some((turns, input)) = self.warm(session, &req, &fingerprints).await {
            send(&turns, Turn { input, sink }).await?;
            return Ok(rx);
        }
        let branch = self.branch(&req, &fingerprints).await;
        let plan = self.plan(&req, &fingerprints, branch)?;
        let (turns, input) = self.start(session, req, plan)?;
        send(&turns, Turn { input, sink }).await?;
        Ok(rx)
    }

    async fn warm(
        &self,
        session: &str,
        req: &TurnRequest,
        fingerprints: &[Fingerprint],
    ) -> Option<(mpsc::Sender<Turn>, Input)> {
        let (key, turns, commands, input, change) = {
            let mut inner = self.inner.lock().unwrap();
            let mut found = None;
            for (key, entry) in inner.procs.iter_mut().filter(|(_, e)| e.maki == session) {
                self.index_echoed(key, entry, req, fingerprints);
                if found.is_none()
                    && let Some((input, change)) = warm_input(&entry.handle, req)
                {
                    entry.last_used = Instant::now();
                    let handle = &entry.handle;
                    found = Some((
                        key.clone(),
                        handle.turns.clone(),
                        handle.commands.clone(),
                        input,
                        change,
                    ));
                }
            }
            found?
        };
        if let Some(change) = change {
            if let Err(err) = reconfigure(&commands, change).await {
                warn!(session, "could not change the live claude process: {err}");
                self.inner.lock().unwrap().procs.remove(&key);
                return None;
            }
            if let Some(entry) = self.inner.lock().unwrap().procs.get_mut(&key) {
                entry.handle.config = req.config.clone();
            }
        }
        Some((turns, input))
    }

    fn index_echoed(
        &self,
        cc_session: &str,
        entry: &mut Entry,
        req: &TurnRequest,
        fingerprints: &[Fingerprint],
    ) {
        let shared = entry.handle.shared.lock().unwrap();
        let common = shared
            .history
            .iter()
            .zip(&req.messages)
            .take_while(|(a, b)| a == b)
            .count();
        let entries: Vec<IndexEntry> = (entry.indexed..common)
            .filter_map(|pos| {
                let uuid = shared.uuids.get(pos).cloned().flatten()?;
                Some(IndexEntry {
                    pos,
                    prefix: fingerprints[pos].prefix.clone(),
                    message: fingerprints[pos].message.clone(),
                    uuid,
                })
            })
            .collect();
        drop(shared);
        entry.indexed = entry.indexed.max(common);
        if !entries.is_empty()
            && let Err(err) = self.store.append(cc_session, &entries)
        {
            warn!("could not update the fork index: {err}");
        }
    }

    async fn branch(&self, req: &TurnRequest, fingerprints: &[Fingerprint]) -> Option<Branch> {
        let live: HashSet<String> = {
            let inner = self.inner.lock().unwrap();
            inner.procs.keys().cloned().collect()
        };
        for branch in self.store.find(&req.config.model, fingerprints) {
            let wait = if live.contains(&branch.session) {
                SAVE_WAIT
            } else {
                Duration::ZERO
            };
            if self.saved_within(&branch, wait).await {
                return Some(branch);
            }
            warn!(
                session = branch.session,
                "the saved claude session lacks the branch point"
            );
        }
        None
    }

    /// The CLI writes its session file shortly after a turn ends, so a fork right after one waits.
    async fn saved_within(&self, branch: &Branch, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        loop {
            if self.store.saved(&branch.session, &branch.at.uuid) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(SAVE_POLL).await;
        }
    }

    fn plan(
        &self,
        req: &TurnRequest,
        fingerprints: &[Fingerprint],
        branch: Option<Branch>,
    ) -> Result<Plan, ApiError> {
        let model = &req.config.model;
        let start = branch.as_ref().map_or(0, |b| b.at.pos + 1);
        let (last, held) = req.messages[start..]
            .split_last()
            .expect("a branch is never at the last message");
        if last["role"] != "user" {
            return Err(ApiError::invalid("the last message must be from the user"));
        }
        let needs_known = held
            .iter()
            .any(|m| m["role"] == "assistant" && history::has_signed_thinking(m));
        let known = if needs_known {
            self.store.known_messages(model)
        } else {
            HashSet::new()
        };
        let import = held
            .iter()
            .zip(&fingerprints[start..])
            .filter_map(|(message, fp)| {
                if message["role"] == "user" {
                    Some(history::user_line(content(message), false))
                } else {
                    history::assistant_line(message, model, known.contains(&fp.message))
                }
            })
            .collect();
        Ok(Plan {
            branch,
            import,
            line: history::user_line(content(last), true),
        })
    }

    fn start(
        &self,
        session: &str,
        req: TurnRequest,
        plan: Plan,
    ) -> Result<(mpsc::Sender<Turn>, Input), ApiError> {
        let cc_session = uuid::Uuid::new_v4().to_string();
        let inherited = plan.branch.as_ref().map_or(&[][..], |b| &b.inherited);
        self.store
            .create(&cc_session, &req.config.model, inherited)
            .map_err(|err| ApiError::process(format!("could not write the fork index: {err}")))?;
        match &plan.branch {
            Some(b) => info!(
                session,
                from = b.session,
                at = b.at.pos,
                imported = plan.import.len(),
                "forking claude session"
            ),
            None if plan.import.is_empty() => info!(session, "starting claude session"),
            None => info!(
                session,
                imported = plan.import.len(),
                "importing history into a new claude session"
            ),
        }

        let mut inner = self.inner.lock().unwrap();
        inner.next_id += 1;
        let launch = Launch {
            claude: self.settings.claude.clone(),
            cwd: self.settings.cwd.clone(),
            system_file: self
                .dir
                .path()
                .join(format!("system-{}.txt", inner.next_id)),
            config: req.config,
            session_id: cc_session.clone(),
            resume: plan.branch.as_ref().map(|b| Resume {
                session: b.session.clone(),
                at: b.at.uuid.clone(),
            }),
            silence_timeout: self.settings.silence_timeout,
        };
        let handle = process::spawn(launch, self.account.clone())
            .map_err(|err| ApiError::process(process::start_error(&self.settings.claude, &err)))?;
        {
            let mut shared = handle.shared.lock().unwrap();
            shared.uuids = vec![None; req.messages.len()];
            for entry in inherited {
                shared.uuids[entry.pos] = Some(entry.uuid.clone());
            }
            shared.history = req.messages;
            shared.busy = true;
        }
        let turns = handle.turns.clone();
        inner.procs.insert(
            cc_session,
            Entry {
                handle,
                maki: session.to_owned(),
                indexed: plan.branch.as_ref().map_or(0, |b| b.at.pos + 1),
                last_used: Instant::now(),
            },
        );
        let input = Input::User {
            import: plan.import,
            line: plan.line,
        };
        Ok((turns, input))
    }
}

#[derive(Debug, PartialEq)]
struct Change {
    flags: Option<Value>,
    tools: Option<Vec<Value>>,
}

/// `None` when only a new process can serve `to`: another model, system prompt or thinking display, or `max_tokens` going back to the default.
fn live_change(from: &Config, to: &Config) -> Option<Option<Change>> {
    if from.model != to.model || from.system != to.system || from.display != to.display {
        return None;
    }
    let mut flags = Map::new();
    if from.effort != to.effort {
        flags.insert("effortLevel".into(), to.effort.clone().into());
    }
    if from.max_tokens != to.max_tokens {
        let max_tokens = to.max_tokens?;
        flags.insert(
            "env".into(),
            json!({"CLAUDE_CODE_MAX_OUTPUT_TOKENS": max_tokens.to_string()}),
        );
    }
    let change = Change {
        flags: (!flags.is_empty()).then(|| flags.into()),
        tools: (from.tools != to.tools).then(|| to.tools.clone()),
    };
    Some((change.flags.is_some() || change.tools.is_some()).then_some(change))
}

fn warm_input(handle: &Handle, req: &TurnRequest) -> Option<(Input, Option<Change>)> {
    let change = live_change(&handle.config, &req.config)?;
    let mut shared = handle.shared.lock().unwrap();
    if shared.dead || shared.busy {
        return None;
    }
    let n = shared.history.len();
    let (last, prefix) = req.messages.split_last()?;
    if n == 0 || prefix != shared.history.as_slice() || last["role"] != "user" {
        return None;
    }
    let blocks = content(last);
    let input = match &shared.awaiting {
        Some(_) if change.is_some() => return None,
        Some(ids) => {
            let expected: HashSet<&str> = ids.iter().map(String::as_str).collect();
            let given: HashSet<&str> = blocks
                .iter()
                .filter(|b| is_tool_result(b))
                .filter_map(|b| b["tool_use_id"].as_str())
                .collect();
            if blocks.len() != ids.len() || given != expected {
                return None;
            }
            Input::ToolResults(blocks.to_vec())
        }
        None if blocks.iter().any(is_tool_result) => return None,
        None => Input::User {
            import: Vec::new(),
            line: history::user_line(blocks, true),
        },
    };
    shared.busy = true;
    shared.history = req.messages.clone();
    shared.uuids.push(None);
    Some((input, change))
}

async fn send(turns: &mpsc::Sender<Turn>, turn: Turn) -> Result<(), ApiError> {
    turns
        .send(turn)
        .await
        .map_err(|_| ApiError::internal("the claude process is gone"))
}

async fn ask<T>(
    commands: &mpsc::Sender<Command>,
    command: impl FnOnce(oneshot::Sender<Result<T, String>>) -> Command,
) -> Result<T, String> {
    let (reply, answer) = oneshot::channel();
    if commands.send(command(reply)).await.is_err() {
        return Err("the process is gone".into());
    }
    match tokio::time::timeout(CONTROL_TIMEOUT, answer).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(_)) => Err("the process stopped".into()),
        Err(_) => Err("no answer in time".into()),
    }
}

async fn reconfigure(commands: &mpsc::Sender<Command>, change: Change) -> Result<(), String> {
    if let Some(settings) = change.flags {
        let request = json!({"subtype": "apply_flag_settings", "settings": settings});
        ask(commands, |reply| {
            Command::Control(Control { request, reply })
        })
        .await?;
    }
    if let Some(tools) = change.tools {
        ask(commands, |reply| Command::Tools { tools, reply }).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::Display;

    fn config(effort: Option<&str>, max_tokens: Option<u64>, tools: &[&str]) -> Config {
        Config {
            model: "claude-sonnet-5-5".into(),
            system: "be brief".into(),
            tools: tools.iter().map(|t| json!({"name": t})).collect(),
            effort: effort.map(str::to_owned),
            max_tokens,
            display: Display::Summarized,
        }
    }

    #[test]
    fn effort_tokens_and_tools_change_in_place() {
        let low = config(Some("low"), Some(32768), &["read"]);
        assert_eq!(live_change(&low, &low), Some(None));
        assert_eq!(
            live_change(&low, &config(Some("max"), Some(128000), &["read"])),
            Some(Some(Change {
                flags: Some(json!({
                    "effortLevel": "max",
                    "env": {"CLAUDE_CODE_MAX_OUTPUT_TOKENS": "128000"},
                })),
                tools: None,
            }))
        );
        assert_eq!(
            live_change(&low, &config(None, Some(32768), &["read", "bash"])),
            Some(Some(Change {
                flags: Some(json!({"effortLevel": null})),
                tools: Some(vec![json!({"name": "read"}), json!({"name": "bash"})]),
            }))
        );
    }

    #[test]
    fn model_prompt_and_default_tokens_need_a_new_process() {
        let low = config(Some("low"), Some(32768), &[]);
        let mut other = low.clone();
        other.model = "claude-opus-5-5".into();
        assert_eq!(live_change(&low, &other), None);
        let mut other = low.clone();
        other.system = "be verbose".into();
        assert_eq!(live_change(&low, &other), None);
        let mut other = low.clone();
        other.display = Display::Updates;
        assert_eq!(live_change(&low, &other), None);
        assert_eq!(live_change(&low, &config(Some("low"), None, &[])), None);
    }
}

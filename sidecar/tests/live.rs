mod common;

use std::process::Command;

use common::cli::{Cli, Project};
use common::sidecar::{Reply, Sidecar};
use serde_json::{Value, json};

const MODEL: &str = "claude-sonnet-5-5";
const OTHER_MODEL: &str = "claude-haiku-5-5";
const FORKED: &str = "forking claude session";
const STARTED: &str = "starting claude session";
const IMPORTED: &str = "importing history into a new claude session";
const CLI_EXIT: std::time::Duration = std::time::Duration::from_secs(2);

#[test]
fn claude_matches_pin() {
    common::assert_pinned_claude();
}

#[test]
fn the_cli_is_signed_in_to_a_subscription() {
    common::assert_pinned_claude();
    let mut cmd = Command::new("claude");
    cmd.args(["auth", "status"]);
    for key in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
    ] {
        cmd.env_remove(key);
    }
    let output = cmd.output().expect("run claude auth status");
    let status: Value = serde_json::from_slice(&output.stdout).expect("auth status is JSON");
    assert_eq!(
        status["loggedIn"], true,
        "run `claude auth login`: {status}"
    );
    assert_eq!(status["authMethod"], "claude.ai", "{status}");
    assert_eq!(status["apiProvider"], "firstParty", "{status}");
}

/// The API only caches a prefix above a minimum length.
fn system_prompt() -> String {
    let mut prompt = String::from("You are maki, a coding agent. Be brief.\n");
    for n in 1..=150 {
        prompt.push_str(&format!(
            "Rule {n}: answer in as few words as the question allows and never invent file contents.\n"
        ));
    }
    prompt
}

fn body(messages: &[Value], effort: &str, max_tokens: u64, display: &str) -> Value {
    json!({
        "model": MODEL,
        "max_tokens": max_tokens,
        "stream": true,
        "thinking": {"type": "adaptive", "display": display},
        "output_config": {"effort": effort},
        "system": [{"type": "text", "text": system_prompt(), "cache_control": {"type": "ephemeral"}}],
        "tools": [{
            "name": "read",
            "description": "Read a file.",
            "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
            "cache_control": {"type": "ephemeral"},
        }],
        "messages": messages,
    })
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "text", "text": text}]})
}

fn text(reply: &Reply) -> String {
    reply
        .blocks()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect()
}

struct Live {
    sidecar: Sidecar,
    state: tempfile::TempDir,
    project: Project,
    spent: u64,
    display: &'static str,
}

impl Live {
    fn start() -> Self {
        common::assert_pinned_claude();
        let project = Project::new();
        let state = tempfile::tempdir().unwrap();
        let sidecar = Sidecar::live(state.path(), project.path());
        Self {
            sidecar,
            state,
            project,
            spent: 0,
            display: "summarized",
        }
    }

    fn restart(&mut self) {
        self.sidecar.stop();
        self.sidecar = Sidecar::live(self.state.path(), self.project.path());
    }

    async fn turn(&mut self, session: &str, messages: &[Value], effort: &str) -> Reply {
        self.turn_with(session, messages, effort, 32768).await
    }

    async fn turn_with(
        &mut self,
        session: &str,
        messages: &[Value],
        effort: &str,
        max_tokens: u64,
    ) -> Reply {
        let reply = self
            .sidecar
            .post(session, &body(messages, effort, max_tokens, self.display))
            .await;
        assert_eq!(reply.status, 200, "{:?}", reply.error);
        assert!(reply.error.is_none(), "{:?}", reply.error);
        self.spent += [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ]
        .iter()
        .map(|f| reply.usage(f))
        .sum::<u64>();
        reply
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        eprintln!("tokens spent: {}", self.spent);
        self.sidecar.stop();
        // The orphaned CLI processes exit on stdin EOF and can still write their session file.
        std::thread::sleep(CLI_EXIT);
    }
}

fn session() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[tokio::test]
async fn parallel_tools_and_a_fork_at_a_tool_use() {
    let mut l = Live::start();
    let s = session();
    let ask = user(
        "Call the read tool on a.txt and on b.txt, both in this one response, then say what they contain in one line.",
    );
    let first = l.turn(&s, std::slice::from_ref(&ask), "low").await;
    assert_eq!(first.stop_reason(), "tool_use");
    let ids: Vec<Value> = first
        .blocks()
        .iter()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| b["id"].clone())
        .collect();
    assert_eq!(ids.len(), 2, "{:?}", first.blocks());
    let results = |a: &str, b: &str| {
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": ids[0], "content": a},
            {"type": "tool_result", "tool_use_id": ids[1], "content": b},
        ]})
    };

    let second = l
        .turn(
            &s,
            &[ask.clone(), first.assistant(), results("apple", "banana")],
            "low",
        )
        .await;
    assert_eq!(second.stop_reason(), "end_turn");
    assert!(
        text(&second).to_lowercase().contains("apple"),
        "{}",
        text(&second)
    );

    l.restart();
    let fork = l
        .turn(
            &s,
            &[ask, first.assistant(), results("cherry", "date")],
            "low",
        )
        .await;
    assert_eq!(l.sidecar.logged(FORKED), 1);
    assert_eq!(fork.stop_reason(), "end_turn");
    assert!(
        text(&fork).to_lowercase().contains("cherry"),
        "{}",
        text(&fork)
    );
    assert!(
        fork.usage("cache_read_input_tokens") > 0,
        "{:?}",
        fork.events
    );
}

#[tokio::test]
async fn a_warm_turn_reads_the_cache_and_takes_live_changes() {
    let mut l = Live::start();
    let s = session();
    let ask = user("Name a color. One word.");
    let first = l.turn(&s, std::slice::from_ref(&ask), "low").await;
    let second = l
        .turn_with(
            &s,
            &[ask, first.assistant(), user("Another one. One word.")],
            "medium",
            51200,
        )
        .await;
    assert_eq!(l.sidecar.logged(STARTED), 1);
    assert_eq!(l.sidecar.logged(FORKED) + l.sidecar.logged(IMPORTED), 0);
    assert!(
        second.usage("cache_read_input_tokens") > 0,
        "{:?}",
        second.events
    );
}

#[tokio::test]
async fn a_rewind_after_a_restart_forks_with_the_cache() {
    let mut l = Live::start();
    let s = session();
    let ask = user("Name a fruit. One word.");
    let first = l.turn(&s, std::slice::from_ref(&ask), "low").await;
    l.turn(
        &s,
        &[
            ask.clone(),
            first.assistant(),
            user("Name a vegetable. One word."),
        ],
        "low",
    )
    .await;

    l.restart();
    let fork = l
        .turn(
            &s,
            &[ask, first.assistant(), user("Name a tree. One word.")],
            "low",
        )
        .await;
    assert_eq!(l.sidecar.logged(FORKED), 1);
    assert!(
        fork.usage("cache_read_input_tokens") > 0,
        "{:?}",
        fork.events
    );
}

#[tokio::test]
async fn an_import_replays_signed_thinking() {
    let mut l = Live::start();
    let s = session();
    let ask = user(
        "Work it out step by step before answering: what is 7^7 mod 13? Answer with the number only.",
    );
    let first = l.turn(&s, std::slice::from_ref(&ask), "high").await;
    assert!(
        signed(&first.blocks()),
        "{MODEL} produced no signed thinking: {:?}",
        first.blocks()
    );
    l.turn(
        &s,
        &[ask, first.assistant(), user("Thanks. Say ok.")],
        "high",
    )
    .await;

    let other = session();
    let imported = l
        .turn(
            &other,
            &[
                user("Earlier we did some modular arithmetic. Here is the answer you gave."),
                first.assistant(),
                user("Now add 1. Answer with the number only."),
            ],
            "high",
        )
        .await;
    assert_eq!(l.sidecar.logged(IMPORTED), 1);
    assert_eq!(imported.stop_reason(), "end_turn");
}

#[tokio::test]
async fn progress_updates_hide_the_reasoning() {
    let mut l = Live::start();
    l.display = "updates";
    let s = session();
    let files = [
        (
            "a.txt",
            "The next file is named after 7^7 mod 13, like 5.txt.",
        ),
        (
            "6.txt",
            "The next file is named after 3^20 mod 17, like 5.txt.",
        ),
        ("13.txt", "The answer is 42."),
    ];
    let mut messages = vec![user(
        "Read a.txt with the read tool and follow the clues file by file until you find the answer. Then say the answer.",
    )];
    let mut hidden = 0;
    for _ in 0..6 {
        let reply = l.turn(&s, &messages, "high").await;
        let blocks = reply.blocks();
        for (i, block) in blocks.iter().enumerate() {
            if block["type"] != "thinking" {
                continue;
            }
            if block["thinking"].as_str().unwrap_or_default().is_empty() {
                hidden += 1;
            } else {
                assert_eq!(
                    blocks.get(i + 1).map(|b| &b["type"]),
                    Some(&json!("tool_use")),
                    "thinking text that is not a progress update: {blocks:?}"
                );
            }
        }
        messages.push(reply.assistant());
        if reply.stop_reason() != "tool_use" {
            assert!(text(&reply).contains("42"), "{}", text(&reply));
            assert!(hidden > 0, "no empty reasoning block");
            return;
        }
        let results: Vec<Value> = blocks
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| {
                let path = b["input"]["path"].as_str().unwrap_or_default();
                let content = files
                    .iter()
                    .find(|(name, _)| path.rsplit('/').next() == Some(name))
                    .map_or("no such file", |(_, content)| content);
                json!({"type": "tool_result", "tool_use_id": b["id"], "content": content})
            })
            .collect();
        messages.push(json!({"role": "user", "content": results}));
    }
    panic!("no answer after 6 turns");
}

#[tokio::test]
async fn a_cancelled_answer_forks_on_the_next_request() {
    let mut l = Live::start();
    let s = session();
    let hi = user("Say hi.");
    let first = l.turn(&s, std::slice::from_ref(&hi), "low").await;
    let count = user("Count from 1 to 400, comma separated, nothing else.");
    l.sidecar
        .post_and_cancel(
            &s,
            &body(
                &[hi.clone(), first.assistant(), count.clone()],
                "low",
                32768,
                "summarized",
            ),
            "content_block_delta",
            20,
        )
        .await;

    let cut = json!({"role": "assistant", "content": [{"type": "text", "text": "1, 2, 3"}]});
    let next = l
        .turn(
            &s,
            &[
                hi,
                first.assistant(),
                count,
                cut,
                user("Stop there and say done."),
            ],
            "low",
        )
        .await;
    assert_eq!(l.sidecar.logged(FORKED), 1);
    assert_eq!(next.stop_reason(), "end_turn");
}

#[tokio::test]
async fn usage_and_models_come_from_the_account() {
    let mut l = Live::start();
    let models = l.sidecar.client("models");
    assert!(models.ok, "{}", models.stderr);
    let ids: Vec<&str> = models.out["body"]["data"]
        .as_array()
        .expect("model list")
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(ids.contains(&MODEL), "{ids:?}");

    l.turn(&session(), &[user("Say ok.")], "low").await;
    let usage = l.sidecar.client("usage");
    assert_eq!(usage.out["status"], 200, "{} {}", usage.out, usage.stderr);
    let body = &usage.out["body"];
    assert!(
        body["plan"].as_str().is_some_and(|p| !p.is_empty()),
        "{body}"
    );
    let limits = body["limits"].as_array().expect("limits");
    assert!(!limits.is_empty(), "{body}");
    assert!(
        limits
            .iter()
            .all(|l| l["label"].is_string() && l["percentage"].is_number()),
        "{body}"
    );
}

struct Subagent {
    name: &'static str,
    messages: Vec<Value>,
    done: bool,
}

impl Subagent {
    fn new(name: &'static str) -> Self {
        let mut prompt = format!("You are subagent {name}. Background notes follow.\n");
        for n in 1..=200 {
            prompt.push_str(&format!(
                "Note {name}-{n}: the {name} module keeps its state in file {name}_{n}.txt and never shares it.\n"
            ));
        }
        prompt.push_str(&format!(
            "Task: read {name}_1.txt, {name}_2.txt and {name}_3.txt with the read tool, one file per response. \
             Wait for each result before the next call. After the third result, reply with the three contents joined by spaces."
        ));
        Self {
            name,
            messages: vec![user(&prompt)],
            done: false,
        }
    }
}

fn usage_row(label: &str, reply: &Reply) -> String {
    let start = reply
        .events
        .iter()
        .find(|e| e["type"] == "message_start")
        .map(|e| e["message"]["usage"]["cache_creation"].clone())
        .unwrap_or(Value::Null);
    format!(
        "{label:<14} read {:>7} write {:>7} input {:>6} output {:>5} {start}",
        reply.usage("cache_read_input_tokens"),
        reply.usage("cache_creation_input_tokens"),
        reply.usage("input_tokens"),
        reply.usage("output_tokens"),
    )
}

#[tokio::test]
async fn parallel_subagents_in_one_session_stay_warm() {
    let mut l = Live::start();
    let s = session();
    let before = l.sidecar.client("usage").out["body"].clone();
    let mut rows = Vec::new();

    let ask = user("Plan: two helpers will read some files. Say ok.");
    let plan = l.turn(&s, std::slice::from_ref(&ask), "low").await;
    rows.push(usage_row("orchestrator", &plan));

    let mut agents = [Subagent::new("alpha"), Subagent::new("beta")];
    for step in 1..=6 {
        for agent in agents.iter_mut().filter(|a| !a.done) {
            let reply = l.turn(&s, &agent.messages, "low").await;
            rows.push(usage_row(&format!("{} {step}", agent.name), &reply));
            agent.messages.push(reply.assistant());
            let calls: Vec<Value> = reply
                .blocks()
                .into_iter()
                .filter(|b| b["type"] == "tool_use")
                .collect();
            if reply.stop_reason() != "tool_use" || calls.is_empty() {
                agent.done = true;
                continue;
            }
            let results: Vec<Value> = calls
                .iter()
                .map(|c| {
                    let path = c["input"]["path"].as_str().unwrap_or_default();
                    json!({"type": "tool_result", "tool_use_id": c["id"], "content": format!("{}-word", path.trim_end_matches(".txt"))})
                })
                .collect();
            agent
                .messages
                .push(json!({"role": "user", "content": results}));
        }
    }
    assert!(agents.iter().all(|a| a.done), "subagents did not finish");

    let summary: Vec<String> = agents
        .iter()
        .map(|a| {
            let last = a.messages.last().unwrap();
            format!("{}: {}", a.name, last["content"])
        })
        .collect();
    let follow = l
        .turn(
            &s,
            &[
                ask,
                plan.assistant(),
                user(&format!(
                    "Helpers finished.\n{}\nSay done.",
                    summary.join("\n")
                )),
            ],
            "low",
        )
        .await;
    rows.push(usage_row("orchestrator", &follow));
    let after = l.sidecar.client("usage").out["body"].clone();

    let (started, forked, imported) = (
        l.sidecar.logged(STARTED),
        l.sidecar.logged(FORKED),
        l.sidecar.logged(IMPORTED),
    );
    eprintln!("{}", rows.join("\n"));
    eprintln!("started {started} forked {forked} imported {imported}");
    eprintln!("usage before {before}\nusage after {after}");
    assert_eq!(forked + imported, 0);
}

fn assistant_content(events: &[Value]) -> Vec<Value> {
    events
        .iter()
        .filter(|e| e["type"] == "assistant")
        .flat_map(|e| {
            e["message"]["content"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect()
}

fn signed(content: &[Value]) -> bool {
    content
        .iter()
        .any(|b| b["type"] == "thinking" && b["signature"].as_str().is_some_and(|s| !s.is_empty()))
}

/// The sidecar never sends this. The test pins what the API did when it happened: it accepted it.
#[test]
fn a_signature_from_another_model() {
    common::assert_pinned_claude();
    let project = Project::new();
    let question = "Work it out step by step before answering: what is 7^7 mod 13? Answer with the number only.";

    let mut first = Cli::start(project.path(), MODEL, "max");
    first.user(question, true);
    let answer = assistant_content(&first.until_result());
    drop(first);
    assert!(
        signed(&answer),
        "{MODEL} produced no signed thinking: {answer:?}"
    );

    let mut other = Cli::start(project.path(), OTHER_MODEL, "high");
    other.user(question, false);
    let held = other.until_result();
    assert_eq!(held.last().unwrap()["num_turns"], 0, "{held:?}");
    other.send(&json!({"type": "assistant", "message": {"role": "assistant", "model": OTHER_MODEL, "content": answer}}));
    other.user("Now add 1. Answer with the number only.", true);
    let events = other.until_result();
    let result = events.last().unwrap();
    let synthetic = events
        .iter()
        .any(|e| e["type"] == "assistant" && e["message"]["model"] == "<synthetic>");
    assert!(
        result["subtype"] == "success" && result["is_error"] == false && !synthetic,
        "the API's handling changed: {result}"
    );
}
